use coterm_contracts::dto::{
    ClaudeModel, Conversation, ConversationSummary, CreateConversationInput, CreateProjectInput,
    EventType, Project, ProviderSessionStatus,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    AppendEventInput, ProviderSessionPatch, Repository, Result, StorageError, TurnCompletionStatus,
};

struct Fixture {
    repository: Repository,
    project: Project,
    conversation: Conversation,
}

#[test]
fn crud_project_prepend_pin_reorder_bump_and_archive_match_typescript() {
    let mut repository = Repository::open_in_memory().expect("repository");
    let first = create_project(&mut repository, "first");
    let second = create_project(&mut repository, "second");
    let third = create_project(&mut repository, "third");
    assert_eq!((first.order, second.order, third.order), (0, -1, -2));
    assert_eq!(
        project_ids(&repository),
        vec![third.id.clone(), second.id.clone(), first.id.clone()]
    );
    assert!(Uuid::parse_str(&first.id).is_ok());
    assert_eq!(first.created_at, first.updated_at);
    assert!(first.created_at.ends_with('Z'));

    let pinned = repository
        .set_project_pinned(&first.id, true)
        .expect("pin project");
    assert!(pinned.pinned);
    assert_eq!(project_ids(&repository)[0], first.id);
    let old_timestamp = repository
        .get_project(&third.id)
        .expect("query")
        .expect("third")
        .updated_at;
    let reordered = repository
        .reorder_projects(&[second.id.clone(), third.id.clone(), first.id.clone()])
        .expect("valid exact order");
    assert_eq!(reordered[0].id, first.id, "pin group dominates order");
    for invalid in [
        vec![second.id.clone()],
        vec![second.id.clone(), second.id.clone(), first.id.clone()],
        vec![
            second.id.clone(),
            third.id.clone(),
            "00000000-0000-0000-0000-000000000000".to_owned(),
        ],
    ] {
        let error = repository
            .reorder_projects(&invalid)
            .expect_err("stale project order");
        assert_eq!(
            error.to_string(),
            "Project order is stale; refresh and try again."
        );
    }

    let moved = repository
        .bump_project_to_top(&third.id)
        .expect("bump")
        .expect("third moves");
    assert_eq!(
        moved,
        vec![first.id.clone(), third.id.clone(), second.id.clone()]
    );
    assert_eq!(
        repository
            .get_project(&third.id)
            .expect("query")
            .expect("third")
            .updated_at,
        old_timestamp,
        "bump must not look like a content edit"
    );
    assert!(
        repository
            .bump_project_to_top(&third.id)
            .expect("already head")
            .is_none()
    );
    assert!(
        repository
            .bump_project_to_top("missing")
            .expect("missing")
            .is_none()
    );

    let archived = repository
        .set_project_archived(&second.id, true)
        .expect("archive project");
    assert!(archived.archived);
    assert_eq!(
        project_ids(&repository),
        vec![first.id.clone(), third.id.clone()]
    );
    assert_eq!(
        repository
            .list_archived_projects()
            .expect("archived")
            .iter()
            .map(|project| project.id.as_str())
            .collect::<Vec<_>>(),
        vec![second.id.as_str()]
    );
    repository
        .set_project_archived(&second.id, false)
        .expect("restore project");
    assert!(!repository.list_projects().expect("active").is_empty());
    let missing = repository.rename_project("missing", "none");
    assert!(matches!(
        missing,
        Err(StorageError::NotFound("Project not found."))
    ));
}

#[test]
fn crud_conversations_continuation_summary_archive_and_native_sessions() {
    let mut fixture = fixture();
    let Fixture {
        repository,
        project,
        conversation,
    } = &mut fixture;
    assert_eq!(conversation.active_provider, "claude-official");
    assert_eq!(conversation.primary_provider, "claude-official");
    assert_eq!(conversation.claude_model, ClaudeModel::Default);
    assert_eq!(conversation.summary, None);
    assert_eq!(conversation.created_at, conversation.updated_at);

    let summary = ConversationSummary {
        brief: "摘要".to_owned(),
        long_term_goal: "維持相容性 🦀".to_owned(),
        recent_summary: "完成 CRUD".to_owned(),
        updated_at: "2026-11-19T09:08:07.006Z".to_owned(),
        partial: true,
    };
    let summarized = repository
        .save_conversation_summary(&conversation.id, "改名後對話", &summary)
        .expect("summary");
    assert_eq!(summarized.updated_at, summary.updated_at);
    assert_eq!(summarized.summary, Some(summary.clone()));
    repository
        .set_conversation_claude_model(&conversation.id, ClaudeModel::Opus)
        .expect("model");
    let continuation = repository
        .create_continuation_conversation(&conversation.id, "codex-official")
        .expect("continuation");
    assert_eq!(continuation.name, "改名後對話");
    assert_eq!(continuation.claude_model, ClaudeModel::Opus);
    assert_eq!(continuation.active_provider, "codex-official");
    assert_eq!(continuation.primary_provider, "codex-official");
    assert_eq!(
        continuation.continued_from_conversation_id.as_deref(),
        Some(conversation.id.as_str())
    );
    assert_eq!(
        continuation.handoff_source_conversation_id.as_deref(),
        Some(conversation.id.as_str())
    );
    assert_eq!(continuation.summary, None);
    assert_eq!(continuation.project_id, project.id);
    assert_eq!(
        repository
            .get_conversation(&conversation.id)
            .expect("source")
            .expect("exists")
            .summary,
        Some(summary)
    );

    let session = repository
        .get_or_create_provider_session(&conversation.id, "claude-official")
        .expect("new provider session");
    assert_eq!(session.status, ProviderSessionStatus::Idle);
    assert_eq!(session.native_session_id, None);
    assert_eq!(session.created_at, session.updated_at);
    assert_eq!(
        repository
            .get_or_create_provider_session(&conversation.id, "claude-official")
            .expect("existing provider session"),
        session
    );
    repository
        .update_provider_session(
            &session.id,
            ProviderSessionPatch {
                native_session_id: Some(Some("native-session-1".to_owned())),
                status: Some(ProviderSessionStatus::Running),
            },
        )
        .expect("start native session");
    repository
        .set_active_provider(&conversation.id, "codex-official")
        .expect("active provider");
    let switched = repository
        .get_conversation(&conversation.id)
        .expect("query")
        .expect("conversation");
    assert_eq!(switched.active_provider, "codex-official");
    assert_eq!(switched.primary_provider, "claude-official");
    repository
        .update_provider_session(
            &session.id,
            ProviderSessionPatch {
                native_session_id: Some(None),
                status: None,
            },
        )
        .expect("null native ID preserves");
    let updated = repository
        .find_provider_session(&conversation.id, "claude-official")
        .expect("query")
        .expect("session");
    assert_eq!(
        updated.native_session_id.as_deref(),
        Some("native-session-1")
    );
    assert_eq!(updated.status, ProviderSessionStatus::Running);
    assert_eq!(
        repository
            .find_conversation_by_native_session("claude-official", "native-session-1")
            .expect("native reverse lookup")
            .expect("conversation")
            .id,
        conversation.id
    );
    let projected = repository
        .list_project_sessions(&project.id)
        .expect("project session projection");
    assert_eq!(projected.len(), 1);
    assert_eq!(
        projected[0].provider_session_id.as_deref(),
        Some(session.id.as_str())
    );
    assert_eq!(projected[0].token_totals, None);

    repository
        .set_project_archived(&project.id, true)
        .expect("archive project");
    assert!(
        repository
            .list_conversations(None)
            .expect("active")
            .is_empty()
    );
    assert!(
        repository
            .list_project_sessions(&project.id)
            .expect("archived projection")
            .is_empty()
    );
    let archived = repository
        .list_archived_conversations()
        .expect("archived OR project archived");
    assert!(archived.iter().any(|item| item.id == conversation.id));
    assert!(
        !archived
            .iter()
            .find(|item| item.id == conversation.id)
            .expect("source")
            .archived
    );
    repository
        .set_project_archived(&project.id, false)
        .expect("restore project");
    repository
        .set_conversation_archived(&conversation.id, true)
        .expect("archive conversation");
    assert!(
        repository
            .list_conversations(Some(&project.id))
            .expect("active project conversations")
            .iter()
            .all(|item| item.id != conversation.id)
    );
    assert_eq!(
        repository
            .update_provider_session("missing", ProviderSessionPatch::default())
            .expect_err("missing session")
            .to_string(),
        "Provider session not found."
    );
}

#[test]
fn crud_event_sequence_parent_timestamps_limit_and_corrupt_payload() {
    let mut fixture = fixture();
    let turn_id = fixture
        .repository
        .start_turn(&fixture.conversation.id, None, None)
        .expect("start turn");
    assert!(Uuid::parse_str(&turn_id).is_ok());
    let mut expected_created_at = Vec::new();
    for index in 0..3 {
        let event = fixture
            .repository
            .append_event(AppendEventInput {
                conversation_id: fixture.conversation.id.clone(),
                turn_id: turn_id.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type: if index == 0 {
                    EventType::UserMessage
                } else {
                    EventType::AssistantFinal
                },
                summary: format!("事件 {index} 🦀"),
                payload: Map::from_iter([
                    ("text".to_owned(), Value::String(format!("第 {index} 則"))),
                    ("nested".to_owned(), json!({"array": [index, null, false]})),
                ]),
            })
            .expect("append event");
        assert_eq!(event.sequence, index);
        assert!(Uuid::parse_str(&event.id).is_ok());
        assert_eq!(event.payload["nested"]["array"][0], json!(index));
        expected_created_at.push(event.created_at.clone());
    }
    let listed = fixture
        .repository
        .list_events(&fixture.conversation.id, 2)
        .expect("limited oldest events");
    assert_eq!(
        listed
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(listed[0].summary, "事件 0 🦀");
    assert_eq!(
        fixture
            .repository
            .get_conversation(&fixture.conversation.id)
            .expect("conversation")
            .expect("exists")
            .updated_at,
        expected_created_at[2]
    );
    let project_time = fixture
        .repository
        .get_project(&fixture.project.id)
        .expect("project")
        .expect("exists")
        .updated_at;
    assert_eq!(project_time, expected_created_at[2]);
    fixture
        .repository
        .complete_turn(&turn_id, TurnCompletionStatus::Completed)
        .expect("complete turn");
    let turn = fixture
        .repository
        .database()
        .connection()
        .query_row(
            "SELECT status, completed_at FROM turns WHERE id = ?1",
            [&turn_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .expect("stored turn");
    assert_eq!(turn.0, "completed");
    assert!(turn.1.is_some());

    fixture
        .repository
        .database()
        .connection()
        .execute(
            "UPDATE events SET payload_json = '{not-json' WHERE conversation_id = ?1 AND sequence = 0",
            [&fixture.conversation.id],
        )
        .expect("synthetic legacy corruption");
    let recovered = fixture
        .repository
        .list_events(&fixture.conversation.id, 1)
        .expect("corrupt payload fallback");
    assert_eq!(
        recovered[0].payload,
        Map::from_iter([("_corrupted".to_owned(), Value::Bool(true))])
    );
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "UPDATE conversations SET summary_json = '{bad' WHERE id = ?1",
            [&fixture.conversation.id],
        )
        .expect("synthetic corrupt summary");
    assert_eq!(
        fixture
            .repository
            .get_conversation(&fixture.conversation.id)
            .expect("conversation")
            .expect("exists")
            .summary,
        None
    );
}

#[test]
fn crud_attachment_selection_and_delete_cascades_preserve_files() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let file_path = temporary.path().join("attachment.txt");
    std::fs::write(&file_path, "synthetic attachment").expect("attachment file");
    let mut fixture = fixture();
    let first = fixture
        .repository
        .add_attachment(
            &fixture.conversation.id,
            "筆記.txt",
            "text/plain",
            file_path.to_str().expect("UTF-8 path"),
            20,
        )
        .expect("attachment");
    let second = fixture
        .repository
        .add_attachment(
            &fixture.conversation.id,
            "二.txt",
            "text/plain",
            "/virtual/second.txt",
            30,
        )
        .expect("second attachment");
    assert_eq!(first.name, "筆記.txt");
    assert_eq!(first.size, 20);
    assert_eq!(
        fixture
            .repository
            .list_attachments(&fixture.conversation.id)
            .expect("list")
            .len(),
        2
    );
    assert_eq!(
        fixture
            .repository
            .get_attachment_paths(
                &fixture.conversation.id,
                &[second.id.clone(), first.id.clone()],
            )
            .expect("caller order"),
        vec![
            "/virtual/second.txt".to_owned(),
            file_path.to_string_lossy().into_owned()
        ]
    );
    assert!(
        fixture
            .repository
            .get_attachment_paths(&fixture.conversation.id, &[])
            .expect("empty")
            .is_empty()
    );
    for invalid in [
        vec![first.id.clone(), first.id.clone()],
        vec!["00000000-0000-0000-0000-000000000000".to_owned()],
    ] {
        assert_eq!(
            fixture
                .repository
                .get_attachment_paths(&fixture.conversation.id, &invalid)
                .expect_err("invalid attachment selection")
                .to_string(),
            "Attachment selection is invalid."
        );
    }
    let disposable = fixture
        .repository
        .add_attachment(
            &fixture.conversation.id,
            "delete.txt",
            "text/plain",
            "/virtual/delete.txt",
            1,
        )
        .expect("disposable attachment");
    assert_eq!(
        fixture
            .repository
            .delete_attachment(&disposable.id)
            .expect("first delete"),
        Some("/virtual/delete.txt".to_owned())
    );
    assert_eq!(
        fixture
            .repository
            .delete_attachment(&disposable.id)
            .expect("idempotent delete"),
        None
    );
    let other = create_conversation(&mut fixture.repository, &fixture.project.id, "other");
    assert!(
        fixture
            .repository
            .get_attachment_paths(&other.id, std::slice::from_ref(&first.id))
            .is_err(),
        "cross-conversation selection must fail"
    );
    let turn = fixture
        .repository
        .start_turn(&fixture.conversation.id, None, None)
        .expect("turn");
    fixture
        .repository
        .append_event(event_input(&fixture.conversation.id, &turn))
        .expect("event");
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "INSERT INTO terminal_events(
                id, project_id, terminal_id, type, created_at, sequence, summary, payload_json
             ) VALUES ('terminal-event', ?1, 'terminal', 'output', 'now', 0, 'safe', '{}')",
            [&fixture.project.id],
        )
        .expect("terminal event");
    let deleted = fixture
        .repository
        .delete_conversation(&fixture.conversation.id)
        .expect("conversation cascade");
    assert_eq!(deleted.len(), 2);
    assert!(deleted.contains(&file_path.to_string_lossy().into_owned()));
    assert!(
        file_path.exists(),
        "repository never deletes the physical file"
    );
    assert_eq!(
        count(fixture.repository.database().connection(), "events"),
        0
    );
    assert_eq!(
        count(fixture.repository.database().connection(), "turns"),
        0
    );
    assert_eq!(
        count(fixture.repository.database().connection(), "attachments"),
        0
    );
    assert_eq!(
        count(
            fixture.repository.database().connection(),
            "terminal_events"
        ),
        1
    );
    assert!(
        fixture
            .repository
            .delete_conversation("missing")
            .expect("idempotent")
            .is_empty()
    );

    let remaining = fixture
        .repository
        .add_attachment(
            &other.id,
            "other.txt",
            "text/plain",
            file_path.to_str().expect("path"),
            1,
        )
        .expect("other attachment");
    fixture
        .repository
        .delete_project(&fixture.project.id)
        .expect("project cascade");
    assert!(
        fixture
            .repository
            .get_project(&fixture.project.id)
            .expect("query")
            .is_none()
    );
    assert_eq!(
        count(fixture.repository.database().connection(), "conversations"),
        0
    );
    assert_eq!(
        count(
            fixture.repository.database().connection(),
            "terminal_events"
        ),
        0
    );
    assert_eq!(
        fixture
            .repository
            .delete_attachment(&remaining.id)
            .expect("already cascaded"),
        None
    );
    fixture
        .repository
        .delete_project(&fixture.project.id)
        .expect("project delete idempotent");
    assert!(file_path.exists());
}

#[test]
fn crud_settings_deep_patch_replace_fallback_and_atomic_validation() {
    let mut repository = Repository::open_in_memory().expect("repository");
    let fresh = json!({"theme": "system", "defaultShell": "pwsh"});
    assert_eq!(
        repository
            .get_settings(fresh.clone(), |_| -> Result<Value> {
                panic!("fresh defaults must not run stored-row normalization")
            })
            .expect("fresh settings"),
        fresh
    );
    let original = json!({
        "theme": "dark",
        "defaultWorkspacePath": "/workspace",
        "agentApi": {
            "enabled": true,
            "token": "synthetic-token",
            "rateLimit": {"terminalPerMinute": 10, "browserPerMinute": 20}
        },
        "voice": {
            "enabled": true,
            "lang": "zh-TW",
            "live": {"enabled": false, "apiKey": "synthetic-old", "ttsVoice": "original"}
        },
        "browserNetwork": {"mode": "allowlist", "allowHosts": ["one.test", "two.test"]},
        "customProfiles": {"old": {"model": "old-model"}},
        "onboardingCompleted": true
    });
    repository
        .set_settings(original.clone(), validate_test_settings)
        .expect("full settings replacement");

    let patch = json!({
        "agentApi": {"rateLimit": {"terminalPerMinute": 99}},
        "voice": {"live": {"enabled": true}},
        "browserNetwork": {"allowHosts": []},
        "customProfiles": {"new": {"model": "new-model"}},
        "defaultWorkspacePath": null,
        "onboardingCompleted": false
    });
    let patched = repository
        .update_settings(
            patch.as_object().expect("object patch"),
            fresh.clone(),
            validate_test_settings,
        )
        .expect("deep patch");
    assert_eq!(patched["theme"], "dark");
    assert_eq!(patched["agentApi"]["enabled"], true);
    assert_eq!(patched["agentApi"]["token"], "synthetic-token");
    assert_eq!(patched["agentApi"]["rateLimit"]["terminalPerMinute"], 99);
    assert_eq!(patched["agentApi"]["rateLimit"]["browserPerMinute"], 20);
    assert_eq!(patched["voice"]["lang"], "zh-TW");
    assert_eq!(patched["voice"]["live"]["enabled"], true);
    assert_eq!(patched["voice"]["live"]["apiKey"], "synthetic-old");
    assert_eq!(patched["voice"]["live"]["ttsVoice"], "original");
    assert_eq!(patched["browserNetwork"]["mode"], "allowlist");
    assert_eq!(patched["browserNetwork"]["allowHosts"], json!([]));
    assert_eq!(
        patched["customProfiles"],
        json!({"new": {"model": "new-model"}})
    );
    assert_eq!(patched["defaultWorkspacePath"], Value::Null);
    assert_eq!(patched["onboardingCompleted"], false);
    assert_eq!(
        repository
            .get_settings(fresh.clone(), validate_test_settings)
            .expect("reload settings"),
        patched
    );

    let before = raw_settings(&repository);
    let invalid = Map::from_iter([("proxyUrl".to_owned(), json!("not a URL"))]);
    assert!(
        repository
            .update_settings(&invalid, fresh.clone(), validate_test_settings)
            .is_err()
    );
    assert_eq!(
        raw_settings(&repository),
        before,
        "failed validation is atomic"
    );

    let replacement = json!({"theme": "light", "onboardingCompleted": false});
    assert_eq!(
        repository
            .set_settings(replacement.clone(), validate_test_settings)
            .expect("full replacement"),
        replacement,
        "setSettings never merges the previous value"
    );
    repository
        .database()
        .connection()
        .execute(
            "UPDATE settings SET value_json = '{bad' WHERE key = 'app'",
            [],
        )
        .expect("synthetic malformed settings");
    assert_eq!(
        repository
            .get_settings(fresh.clone(), validate_test_settings)
            .expect("malformed fallback"),
        fresh
    );
    repository
        .database()
        .connection()
        .execute(
            "UPDATE settings SET value_json = '[]' WHERE key = 'app'",
            [],
        )
        .expect("synthetic invalid settings shape");
    assert_eq!(
        repository
            .get_settings(fresh.clone(), validate_test_settings)
            .expect("schema fallback"),
        fresh
    );
    let recovered = repository
        .update_settings(&Map::new(), fresh.clone(), validate_test_settings)
        .expect("patching corrupt row starts from defaults");
    assert_eq!(recovered, fresh);
}

#[test]
fn crud_file_repository_reloads_unicode_json_and_nullable_fields() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("workspace.sqlite");
    let (project_id, conversation_id, attachment_id, event_id) = {
        let mut repository = Repository::open(&path).expect("open file repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: "繁體中文 🦀".to_owned(),
                workspace_path: "/tmp/工作區".to_owned(),
            })
            .expect("project");
        let conversation = create_conversation(&mut repository, &project.id, "對話 💬");
        let turn = repository
            .start_turn(&conversation.id, None, None)
            .expect("turn");
        let event = repository
            .append_event(event_input(&conversation.id, &turn))
            .expect("event");
        let attachment = repository
            .add_attachment(&conversation.id, "📎.txt", "text/plain", "/tmp/📎.txt", 42)
            .expect("attachment");
        (project.id, conversation.id, attachment.id, event.id)
    };
    let repository = Repository::open(&path).expect("reopen file repository");
    let project = repository
        .get_project(&project_id)
        .expect("query")
        .expect("project");
    assert_eq!(project.name, "繁體中文 🦀");
    assert_eq!(project.workspace_path, "/tmp/工作區");
    let conversation = repository
        .get_conversation(&conversation_id)
        .expect("query")
        .expect("conversation");
    assert_eq!(conversation.name, "對話 💬");
    assert_eq!(conversation.continued_from_conversation_id, None);
    assert_eq!(conversation.summary, None);
    assert_eq!(
        repository
            .list_attachments(&conversation_id)
            .expect("attachments")[0]
            .id,
        attachment_id
    );
    assert_eq!(
        repository
            .list_events(&conversation_id, 2000)
            .expect("events")[0]
            .id,
        event_id
    );
}

fn fixture() -> Fixture {
    let mut repository = Repository::open_in_memory().expect("repository");
    let project = create_project(&mut repository, "project");
    let conversation = create_conversation(&mut repository, &project.id, "conversation");
    Fixture {
        repository,
        project,
        conversation,
    }
}

fn create_project(repository: &mut Repository, name: &str) -> Project {
    repository
        .create_project(CreateProjectInput {
            name: name.to_owned(),
            workspace_path: "/workspace".to_owned(),
        })
        .expect("project")
}

fn create_conversation(repository: &mut Repository, project_id: &str, name: &str) -> Conversation {
    repository
        .create_conversation(CreateConversationInput {
            project_id: project_id.to_owned(),
            name: name.to_owned(),
            provider: "claude-official".to_owned(),
        })
        .expect("conversation")
}

fn event_input(conversation_id: &str, turn_id: &str) -> AppendEventInput {
    AppendEventInput {
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        provider_session_id: None,
        turn_group_id: None,
        event_type: EventType::UserMessage,
        summary: "message".to_owned(),
        payload: Map::from_iter([("text".to_owned(), json!("哈囉 🦀"))]),
    }
}

fn project_ids(repository: &Repository) -> Vec<String> {
    repository
        .list_projects()
        .expect("projects")
        .into_iter()
        .map(|project| project.id)
        .collect()
}

fn count(connection: &rusqlite::Connection, table: &str) -> i64 {
    // The table names are fixed test inputs, never external SQL fragments.
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("row count")
}

fn raw_settings(repository: &Repository) -> String {
    repository
        .database()
        .connection()
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'app'",
            [],
            |row| row.get(0),
        )
        .expect("raw settings")
}

fn validate_test_settings(value: Value) -> Result<Value> {
    let object = value
        .as_object()
        .ok_or(StorageError::InvalidInput("Settings must be an object."))?;
    if object.get("proxyUrl").and_then(Value::as_str) == Some("not a URL") {
        return Err(StorageError::InvalidInput("Settings are invalid."));
    }
    if object
        .get("agentApi")
        .and_then(|api| api.get("rateLimit"))
        .and_then(|rate| rate.get("terminalPerMinute"))
        .and_then(Value::as_i64)
        .is_some_and(|rate| !(1..=100).contains(&rate))
    {
        return Err(StorageError::InvalidInput("Settings are invalid."));
    }
    Ok(value)
}
