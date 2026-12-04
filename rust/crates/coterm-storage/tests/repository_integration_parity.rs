use std::fs;
use std::time::{Duration, Instant};

use coterm_contracts::dto::{
    CreateConversationInput, CreateProjectInput, EventType, Project, ProviderSession,
};
use coterm_storage::{AppendEventInput, Repository, TERMINAL_EVENTS_MAX_ROWS, TerminalEventCaps};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

#[test]
fn crud_locale_and_settings_survive_a_real_database_reload() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("state.sqlite");
    let mut repository = Repository::open(&path).expect("file repository");
    let project = create_project(&mut repository, "測試專案");
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id.clone(),
            name: "繁體中文對話".to_owned(),
            provider: "claude-official".to_owned(),
        })
        .expect("conversation");
    let session = create_session(&mut repository, &conversation.id);
    for _ in 0..8 {
        assert_eq!(
            create_session(&mut repository, &conversation.id).id,
            session.id,
            "repeated provider lookup keeps one provider lane"
        );
    }
    let turn = repository
        .start_turn(&conversation.id, Some(&session.id), None)
        .expect("turn");
    for index in 0..24 {
        repository
            .append_event(AppendEventInput {
                conversation_id: conversation.id.clone(),
                turn_id: turn.clone(),
                provider_session_id: Some(session.id.clone()),
                turn_group_id: None,
                event_type: EventType::AssistantProgress,
                summary: format!("event-{index}"),
                payload: Map::from_iter([("index".to_owned(), json!(index))]),
            })
            .expect("ordered event");
    }
    let settings = json!({
        "theme": "light",
        "locale": "en-US",
        "defaultShell": "bash",
        "searchIndexEnabled": false,
        "voice": { "enabled": false, "lang": "zh-TW" }
    });
    repository
        .set_settings(settings.clone(), Ok)
        .expect("persist settings");
    drop(repository);

    let repository = Repository::open(&path).expect("reload database");
    assert_eq!(
        repository.list_projects().expect("projects")[0].name,
        "測試專案"
    );
    let events = repository
        .list_events(&conversation.id, 100)
        .expect("events after reload");
    assert_eq!(events.len(), 24);
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (0..24).collect::<Vec<_>>()
    );
    assert_eq!(
        repository
            .get_settings(Value::Null, Ok)
            .expect("settings after reload"),
        settings
    );
    repository.close_search_index();
}

#[test]
fn wal_allows_a_writer_while_another_connection_holds_a_read_snapshot() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("state.sqlite");
    let mut repository = Repository::open(&path).expect("file repository");
    let reader = Connection::open(&path).expect("second reader connection");
    reader
        .execute_batch("BEGIN;")
        .expect("held read transaction");
    let mut statement = reader
        .prepare("SELECT COUNT(*) FROM projects")
        .expect("reader query");
    let mut rows = statement.query([]).expect("open read snapshot");
    assert_eq!(
        rows.next()
            .expect("snapshot row")
            .expect("read snapshot")
            .get::<_, i64>(0)
            .expect("initial count"),
        0
    );

    let started = Instant::now();
    create_project(&mut repository, "written behind reader");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "WAL writer was blocked by the held read snapshot"
    );
    drop(rows);
    drop(statement);
    reader.execute_batch("ROLLBACK;").expect("release reader");
    assert_eq!(
        reader
            .query_row("SELECT COUNT(*) FROM projects", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("new snapshot"),
        1
    );
    repository.close_search_index();
}

#[test]
fn ledger_scale_prune_vacuum_and_settings_write_match_the_release_regression() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("state.sqlite");
    let mut repository = Repository::open(&path).expect("file repository");
    let project = create_project(&mut repository, "scale");
    let seed = TERMINAL_EVENTS_MAX_ROWS + 50_000;
    let payload80 = "x".repeat(80);
    repository
        .database()
        .connection()
        .execute(
            "INSERT INTO terminal_events(
                id, project_id, terminal_id, type, created_at, sequence, summary, payload_json
             )
             WITH RECURSIVE seq(x) AS (
                SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < ?1
             )
             SELECT printf('bulk-%07d', x), ?2, 'term-bulk', 'terminal.output',
                    strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-' || (x % 3600) || ' seconds'),
                    x, 'bulk event', ?3
             FROM seq",
            params![
                i64::try_from(seed).expect("seed fits SQLite"),
                project.id,
                json!({"text": payload80}).to_string(),
            ],
        )
        .expect("bulk seed");
    repository
        .database()
        .connection()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .expect("checkpoint before measuring file");
    let before = fs::metadata(&path).expect("pre-prune file").len();
    assert!(
        before > 5 * 1024 * 1024,
        "fixture must exercise a real multi-MB ledger"
    );

    assert_eq!(
        repository
            .prune_old_data(30)
            .expect("age prune")
            .deleted_terminal_events,
        0,
        "recent rows belong to the rolling cap, not age retention"
    );
    let overflow = repository
        .prune_terminal_events_overflow("startup", TerminalEventCaps::default())
        .expect("rolling prune");
    assert_eq!(overflow.deleted, 50_000);
    assert_eq!(overflow.remaining_rows, TERMINAL_EVENTS_MAX_ROWS);
    repository.vacuum_after_prune().expect("vacuum after prune");
    let after = fs::metadata(&path).expect("post-prune file").len();
    assert!(
        after < before * 9 / 10,
        "expected {after} < 90% of {before}"
    );

    let started = Instant::now();
    repository
        .set_settings(json!({"theme": "dark", "locale": "en-US"}), Ok)
        .expect("settings write at scale");
    assert!(started.elapsed() < Duration::from_secs(2));

    repository
        .database()
        .connection()
        .execute(
            "UPDATE terminal_events SET created_at = '2020-01-01T00:00:00.000Z'",
            [],
        )
        .expect("age remaining rows");
    let sweep = repository.prune_old_data(30).expect("age remaining rows");
    assert_eq!(sweep.deleted_terminal_events, TERMINAL_EVENTS_MAX_ROWS);
    repository.vacuum_after_prune().expect("final vacuum");
    assert!(fs::metadata(&path).expect("swept file").len() < 2 * 1024 * 1024);
    repository.close_search_index();
}

fn create_project(repository: &mut Repository, name: &str) -> Project {
    repository
        .create_project(CreateProjectInput {
            name: name.to_owned(),
            workspace_path: "/workspace/coterm-parity".to_owned(),
        })
        .expect("project")
}

fn create_session(repository: &mut Repository, conversation_id: &str) -> ProviderSession {
    repository
        .get_or_create_provider_session(conversation_id, "claude-official")
        .expect("provider session")
}
