use std::collections::HashMap;
use std::fs;
use std::time::{Duration, SystemTime};

use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use coterm_contracts::dto::{
    Conversation, CreateConversationInput, CreateProjectInput, EventType, Project,
    ProviderSessionStatus,
};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

#[cfg(unix)]
use crate::housekeeping::prune_aged_files;
use crate::housekeeping::{
    BrowserHousekeepingOptions, CodexHousekeepingOptions, prune_browser_profiles,
    prune_codex_homes, rotate_database_backups, run_storage_housekeeping,
};
use crate::{
    AppendEventInput, AppendTerminalEventInput, ProviderSessionPatch, Repository,
    TERMINAL_EVENTS_MAX_ROWS, TerminalEventCaps, TerminalEventType,
};

struct Fixture {
    repository: Repository,
    project: Project,
    conversation: Conversation,
}

#[test]
fn terminal_append_sequence_redaction_unicode_caps_and_corrupt_payload() {
    let mut fixture = ledger_fixture();
    let original_project_time = fixture.project.updated_at.clone();
    let first = fixture
        .repository
        .append_terminal_event(AppendTerminalEventInput {
            project_id: fixture.project.id.clone(),
            terminal_id: "terminal-a".to_owned(),
            event_type: TerminalEventType::SessionStarted,
            summary: "PowerShell started.".to_owned(),
            payload: Map::new(),
        })
        .expect("first event");
    let secret = "super-secret-token-value";
    let second = fixture
        .repository
        .append_terminal_event(AppendTerminalEventInput {
            project_id: fixture.project.id.clone(),
            terminal_id: "terminal-a".to_owned(),
            event_type: TerminalEventType::Output,
            summary: format!("Bearer {secret}"),
            payload: Map::from_iter([(
                "nested".to_owned(),
                json!({"text": format!("api_key={secret}")}),
            )]),
        })
        .expect("redacted event");
    let other_terminal = fixture
        .repository
        .append_terminal_event(terminal_input(&fixture.project.id, "terminal-b", "other"))
        .expect("independent terminal");
    assert_eq!(
        (first.sequence, second.sequence, other_terminal.sequence),
        (0, 1, 0)
    );
    assert!(second.summary.contains("[REDACTED]"));
    let serialized = serde_json::to_string(&second.payload).expect("payload JSON");
    assert!(!serialized.contains(secret));
    assert_eq!(
        fixture
            .repository
            .get_project(&fixture.project.id)
            .expect("project")
            .expect("exists")
            .updated_at,
        original_project_time,
        "terminal events do not touch workspace timestamps"
    );

    let oversized = fixture
        .repository
        .append_terminal_event(AppendTerminalEventInput {
            project_id: fixture.project.id.clone(),
            terminal_id: "terminal-a".to_owned(),
            event_type: TerminalEventType::Output,
            summary: format!("{}🦀", "s".repeat(999)),
            payload: Map::from_iter([("text".to_owned(), Value::String("🦀".repeat(13_000)))]),
        })
        .expect("bounded event");
    assert_eq!(oversized.summary.encode_utf16().count(), 999);
    assert!(oversized.summary.ends_with('s'));
    assert_eq!(oversized.payload["truncated"], Value::Bool(true));
    assert!(oversized.payload.get("text").is_some());
    assert!(
        oversized.payload["text"]
            .as_str()
            .expect("truncated JSON text")
            .encode_utf16()
            .count()
            <= 24_000
    );

    fixture
        .repository
        .database()
        .connection()
        .execute(
            "UPDATE terminal_events SET payload_json = '{bad' WHERE id = ?1",
            [&second.id],
        )
        .expect("synthetic corruption");
    let events = fixture
        .repository
        .list_recent_terminal_events(&fixture.project.id, 80)
        .expect("recent terminal events");
    assert_eq!(events.len(), 4);
    assert!(events.iter().any(|event| event.id == first.id));
    assert_eq!(
        events
            .iter()
            .find(|event| event.id == second.id)
            .expect("corrupt event")
            .payload,
        Map::new()
    );

    let before = events.len();
    assert!(
        fixture
            .repository
            .append_terminal_event(AppendTerminalEventInput {
                project_id: "missing-project".to_owned(),
                ..terminal_input(&fixture.project.id, "terminal-a", "invalid")
            })
            .is_err()
    );
    assert_eq!(
        fixture
            .repository
            .list_recent_terminal_events(&fixture.project.id, 80)
            .expect("events after failed append")
            .len(),
        before
    );
}

#[test]
fn terminal_append_periodic_overflow_check_uses_repository_counter() {
    let mut fixture = ledger_fixture();
    for index in 0..255 {
        fixture
            .repository
            .append_terminal_event(terminal_input(
                &fixture.project.id,
                "terminal-a",
                &format!("event-{index}"),
            ))
            .expect("append");
    }
    assert_eq!(fixture.repository.appends_since_overflow_check, 255);
    fixture
        .repository
        .append_terminal_event(terminal_input(
            &fixture.project.id,
            "terminal-a",
            "event-255",
        ))
        .expect("256th append");
    assert_eq!(fixture.repository.appends_since_overflow_check, 0);
    fixture
        .repository
        .append_terminal_event(terminal_input(
            &fixture.project.id,
            "terminal-a",
            "event-256",
        ))
        .expect("next cycle");
    assert_eq!(fixture.repository.appends_since_overflow_check, 1);
    assert_eq!(TERMINAL_EVENTS_MAX_ROWS, 50_000);
}

#[test]
fn recovery_marks_every_active_lane_failed_atomically() {
    let mut fixture = ledger_fixture();
    let session = fixture
        .repository
        .get_or_create_provider_session(&fixture.conversation.id, "claude-official")
        .expect("session");
    fixture
        .repository
        .update_provider_session(
            &session.id,
            ProviderSessionPatch {
                native_session_id: None,
                status: Some(ProviderSessionStatus::Running),
            },
        )
        .expect("running session");
    let turn = fixture
        .repository
        .start_turn(&fixture.conversation.id, Some(&session.id), None)
        .expect("running turn");
    for (index, status) in [
        "queued",
        "querying",
        "reviewing",
        "synthesizing",
        "completed",
        "cancelled",
    ]
    .into_iter()
    .enumerate()
    {
        fixture
            .repository
            .database()
            .connection()
            .execute(
                "INSERT INTO turn_groups(id, conversation_id, type, status, chairman, created_at, completed_at)
                 VALUES (?1, ?2, 'council', ?3, 'chair', 'start', ?4)",
                params![
                    format!("group-{status}"),
                    fixture.conversation.id,
                    status,
                    (index >= 4).then_some("already-done")
                ],
            )
            .expect("turn group");
    }
    assert_eq!(
        fixture
            .repository
            .list_running_conversation_ids()
            .expect("running"),
        vec![fixture.conversation.id.clone()]
    );
    fixture
        .repository
        .recover_interrupted_runs()
        .expect("recovery");
    assert!(
        fixture
            .repository
            .list_running_conversation_ids()
            .expect("running after recovery")
            .is_empty()
    );
    let turn_time = scalar_string(
        fixture.repository.database().connection(),
        "SELECT completed_at FROM turns WHERE id = ?1",
        &turn,
    );
    let session_time = scalar_string(
        fixture.repository.database().connection(),
        "SELECT updated_at FROM provider_sessions WHERE id = ?1",
        &session.id,
    );
    let group_time = scalar_string(
        fixture.repository.database().connection(),
        "SELECT completed_at FROM turn_groups WHERE id = 'group-queued'",
        "",
    );
    assert_eq!(turn_time, session_time);
    assert_eq!(turn_time, group_time);
    for status in ["queued", "querying", "reviewing", "synthesizing"] {
        let stored = scalar_string(
            fixture.repository.database().connection(),
            &format!("SELECT status FROM turn_groups WHERE id = 'group-{status}'"),
            "",
        );
        assert_eq!(stored, "failed");
    }
    for status in ["completed", "cancelled"] {
        let stored = fixture
            .repository
            .database()
            .connection()
            .query_row(
                &format!(
                    "SELECT status || '|' || completed_at FROM turn_groups WHERE id = 'group-{status}'"
                ),
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("inactive group");
        assert_eq!(stored, format!("{status}|already-done"));
    }

    let mut rollback = ledger_fixture();
    let rollback_session = rollback
        .repository
        .get_or_create_provider_session(&rollback.conversation.id, "claude-official")
        .expect("session");
    rollback
        .repository
        .update_provider_session(
            &rollback_session.id,
            ProviderSessionPatch {
                native_session_id: None,
                status: Some(ProviderSessionStatus::Running),
            },
        )
        .expect("running");
    let rollback_turn = rollback
        .repository
        .start_turn(&rollback.conversation.id, Some(&rollback_session.id), None)
        .expect("turn");
    rollback
        .repository
        .database()
        .connection()
        .execute_batch("DROP TABLE turn_groups")
        .expect("sabotage third update");
    assert!(rollback.repository.recover_interrupted_runs().is_err());
    assert_eq!(
        scalar_string(
            rollback.repository.database().connection(),
            "SELECT status FROM turns WHERE id = ?1",
            &rollback_turn,
        ),
        "running"
    );
    assert_eq!(
        scalar_string(
            rollback.repository.database().connection(),
            "SELECT status FROM provider_sessions WHERE id = ?1",
            &rollback_session.id,
        ),
        "running"
    );
}

#[test]
fn age_prune_is_selective_and_rolls_back_both_tables() {
    let mut fixture = ledger_fixture();
    let turn = fixture
        .repository
        .start_turn(&fixture.conversation.id, None, None)
        .expect("turn");
    let old = timestamp_days_ago(20);
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "INSERT INTO events(id, conversation_id, turn_id, type, created_at, sequence, summary, payload_json)
             VALUES ('old-event', ?1, ?2, 'user.message', ?3, 0, 'old', '{}')",
            params![fixture.conversation.id, turn, old],
        )
        .expect("old chat event");
    fixture
        .repository
        .append_event(event_input(&fixture.conversation.id, &turn, "recent"))
        .expect("recent chat event");
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
             VALUES ('old-terminal', ?1, 'terminal-a', 'terminal.output', ?2, 0, 'old', '{}')",
            params![fixture.project.id, old],
        )
        .expect("old terminal event");
    fixture
        .repository
        .append_terminal_event(terminal_input(
            &fixture.project.id,
            "terminal-a",
            "recent terminal",
        ))
        .expect("recent terminal event");

    let result = fixture.repository.prune_old_data(7).expect("age prune");
    assert_eq!(result.deleted_events, 1);
    assert_eq!(result.deleted_terminal_events, 1);
    let events = fixture
        .repository
        .list_events(&fixture.conversation.id, 2_000)
        .expect("remaining events");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].payload["text"],
        Value::String("recent".to_owned())
    );
    let terminal = fixture
        .repository
        .list_recent_terminal_events(&fixture.project.id, 80)
        .expect("remaining terminal events");
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0].summary, "recent terminal");
    assert!(
        fixture
            .repository
            .get_conversation(&fixture.conversation.id)
            .expect("conversation")
            .is_some()
    );
    assert_counters_match_rows(fixture.repository.database().connection());

    let mut rollback = ledger_fixture();
    let rollback_turn = rollback
        .repository
        .start_turn(&rollback.conversation.id, None, None)
        .expect("turn");
    rollback
        .repository
        .database()
        .connection()
        .execute(
            "INSERT INTO events(id, conversation_id, turn_id, type, created_at, sequence, summary, payload_json)
             VALUES ('old-rollback', ?1, ?2, 'user.message', ?3, 0, 'old', '{}')",
            params![rollback.conversation.id, rollback_turn, old],
        )
        .expect("old event");
    rollback
        .repository
        .database()
        .connection()
        .execute_batch("DROP TABLE terminal_events")
        .expect("sabotage second delete");
    assert!(rollback.repository.prune_old_data(7).is_err());
    assert_eq!(
        rollback
            .repository
            .list_events(&rollback.conversation.id, 2_000)
            .expect("rolled back events")
            .len(),
        1
    );
}

#[test]
fn overflow_caps_keep_newest_rows_and_allow_one_payload_overshoot() {
    let mut rows = Repository::open_in_memory().expect("repository");
    let project = create_project(&mut rows, "rows");
    for index in 0..30 {
        insert_terminal_event(
            rows.database().connection(),
            &project.id,
            &format!("row-{index}"),
            &format!("2026-01-01T00:00:{index:02}.000Z"),
            "{}",
            index,
        );
    }
    let result = rows
        .prune_terminal_events_overflow(
            "test",
            TerminalEventCaps {
                max_rows: 10,
                ..TerminalEventCaps::default()
            },
        )
        .expect("row cap");
    assert_eq!(result.deleted, 20);
    assert_eq!(result.remaining_rows, 10);
    let remaining = rows
        .list_recent_terminal_events(&project.id, 100)
        .expect("remaining");
    assert_eq!(remaining.first().expect("first").summary, "row-20");
    assert_eq!(remaining.last().expect("last").summary, "row-29");
    let noop = rows
        .prune_terminal_events_overflow(
            "test",
            TerminalEventCaps {
                max_rows: 10,
                ..TerminalEventCaps::default()
            },
        )
        .expect("under-cap noop");
    assert_eq!(noop.deleted, 0);
    assert_eq!(noop.remaining_rows, result.remaining_rows);
    assert_eq!(noop.remaining_payload_bytes, result.remaining_payload_bytes);
    assert_counters_match_rows(rows.database().connection());

    let mut bytes = Repository::open_in_memory().expect("repository");
    let project = create_project(&mut bytes, "bytes");
    for index in 0..10 {
        let payload = json!({"text": format!("{index}-{}", "x".repeat(1_000))}).to_string();
        assert_eq!(payload.len(), 1_013);
        insert_terminal_event(
            bytes.database().connection(),
            &project.id,
            &format!("big-{index}"),
            &format!("2026-01-01T00:00:{index:02}.000Z"),
            &payload,
            index,
        );
    }
    let result = bytes
        .prune_terminal_events_overflow(
            "test",
            TerminalEventCaps {
                max_payload_bytes: 3_100,
                ..TerminalEventCaps::default()
            },
        )
        .expect("payload cap");
    assert_eq!(result.deleted, 6);
    assert_eq!(result.remaining_rows, 4);
    assert!(result.remaining_payload_bytes > 3_100);
    let remaining = bytes
        .list_recent_terminal_events(&project.id, 100)
        .expect("remaining");
    assert_eq!(
        remaining
            .iter()
            .map(|event| event.summary.as_str())
            .collect::<Vec<_>>(),
        vec!["big-6", "big-7", "big-8", "big-9"]
    );
    let single = bytes
        .prune_terminal_events_overflow(
            "single",
            TerminalEventCaps {
                max_rows: 1,
                max_payload_bytes: 1,
            },
        )
        .expect("single newest survivor");
    assert_eq!(single.remaining_rows, 1);
    assert!(single.remaining_payload_bytes > 1);
    assert_counters_match_rows(bytes.database().connection());
}

#[test]
fn overflow_counters_use_sqlite_character_length_and_track_cascades() {
    let mut fixture = ledger_fixture();
    insert_terminal_event(
        fixture.repository.database().connection(),
        &fixture.project.id,
        "unicode",
        "2026-01-01T00:00:00.000Z",
        &json!({"text": "🦀🦀"}).to_string(),
        0,
    );
    insert_terminal_event(
        fixture.repository.database().connection(),
        &fixture.project.id,
        "direct",
        "2026-01-01T00:00:01.000Z",
        "{}",
        0,
    );
    assert_counters_match_rows(fixture.repository.database().connection());
    let counters = counter_map(fixture.repository.database().connection());
    let expected_characters = fixture
        .repository
        .database()
        .connection()
        .query_row(
            "SELECT SUM(LENGTH(payload_json)) FROM terminal_events",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("SQLite text length");
    assert_eq!(
        counters["terminal_events.payload_bytes"],
        expected_characters
    );
    let utf8_bytes = fixture
        .repository
        .database()
        .connection()
        .query_row(
            "SELECT SUM(LENGTH(CAST(payload_json AS BLOB))) FROM terminal_events",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("SQLite UTF-8 length");
    assert!(utf8_bytes > expected_characters);
    fixture
        .repository
        .delete_project(&fixture.project.id)
        .expect("project cascade");
    assert_counters_match_rows(fixture.repository.database().connection());
    assert_eq!(
        counter_map(fixture.repository.database().connection())["terminal_events.rows"],
        0
    );
}

#[test]
fn vacuum_after_prune_shrinks_file_and_leaves_connection_usable() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("ledger.sqlite");
    let mut repository = Repository::open(&path).expect("file repository");
    let project = create_project(&mut repository, "vacuum");
    for index in 0..2_000 {
        insert_terminal_event(
            repository.database().connection(),
            &project.id,
            &format!("large-{index}"),
            &format!("2026-01-01T00:00:{:03}.000Z", index % 1_000),
            &json!({"text": "x".repeat(2_000)}).to_string(),
            index,
        );
    }
    repository
        .database()
        .connection()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .expect("checkpoint before size");
    let before = fs::metadata(&path).expect("before").len();
    repository
        .database()
        .connection()
        .execute("DELETE FROM terminal_events", [])
        .expect("prune rows");
    repository.vacuum_after_prune().expect("vacuum");
    let after = fs::metadata(&path).expect("after").len();
    assert!(after < before, "expected {after} < {before}");
    repository
        .append_terminal_event(terminal_input(&project.id, "terminal-a", "after vacuum"))
        .expect("usable connection");
}

#[test]
fn summary_events_keep_bounded_first_and_last_windows_and_unicode_text() {
    let mut fixture = ledger_fixture();
    let turn = fixture
        .repository
        .start_turn(&fixture.conversation.id, None, None)
        .expect("turn");
    for index in 0..450 {
        let event_type = if index % 2 == 0 {
            EventType::UserMessage
        } else {
            EventType::AssistantFinal
        };
        fixture
            .repository
            .append_event(AppendEventInput {
                conversation_id: fixture.conversation.id.clone(),
                turn_id: turn.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type,
                summary: format!("message-{index}"),
                payload: Map::from_iter([(
                    "text".to_owned(),
                    Value::String(format!("message-{index}")),
                )]),
            })
            .expect("summary source");
    }
    for (event_type, payload) in [
        (
            EventType::ReasoningSummary,
            json!({"text": "not part of final transcript"}),
        ),
        (EventType::AssistantFinal, json!({"other": 42})),
    ] {
        fixture
            .repository
            .append_event(AppendEventInput {
                conversation_id: fixture.conversation.id.clone(),
                turn_id: turn.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type,
                summary: "excluded".to_owned(),
                payload: payload.as_object().cloned().expect("object"),
            })
            .expect("excluded source");
    }
    let selected = fixture
        .repository
        .list_conversation_summary_events(&fixture.conversation.id)
        .expect("summary window");
    assert!(selected.omitted);
    assert_eq!(selected.events.len(), 400);
    assert_eq!(selected.events[0].text, "message-0");
    assert_eq!(selected.events[199].text, "message-199");
    assert_eq!(selected.events[200].text, "message-250");
    assert_eq!(selected.events[399].text, "message-449");
    assert!(
        selected
            .events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );

    let mut small = ledger_fixture();
    let small_turn = small
        .repository
        .start_turn(&small.conversation.id, None, None)
        .expect("turn");
    small
        .repository
        .append_event(event_input(&small.conversation.id, &small_turn, "small"))
        .expect("small event");
    assert!(
        !small
            .repository
            .list_conversation_summary_events(&small.conversation.id)
            .expect("complete small window")
            .omitted
    );
    small
        .repository
        .append_event(event_input(
            &small.conversation.id,
            &small_turn,
            &"🦀".repeat(20_001),
        ))
        .expect("long Unicode event");
    let truncated = small
        .repository
        .list_conversation_summary_events(&small.conversation.id)
        .expect("truncated summary");
    assert!(truncated.omitted);
    let long = truncated.events.last().expect("long event");
    assert_eq!(long.text.chars().count(), 20_000);
    assert_eq!(long.original_length, 20_001);
}

#[test]
fn backup_rotation_preserves_active_ledger_and_sqlite_sidecars() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let user_data = temporary.path().join("userData");
    let ledger_dir = temporary.path().join("ledger");
    fs::create_dir_all(&user_data).expect("user data");
    fs::create_dir_all(&ledger_dir).expect("ledger dir");
    let ledger = ledger_dir.join("ai-terminal.sqlite");
    write(&ledger, "ledger");
    for (name, age_days) in [("bak-a", 10), ("bak-b", 5), ("bak-c", 1)] {
        let path = user_data.join(name);
        write(&path, name);
        age_files(&path, age_days);
    }
    let recovery = suffixed(&ledger, ".before-restore");
    write(&recovery, "recovery");
    let staging = suffixed(&ledger, ".restore");
    write(&staging, "staging");
    for name in ["session-index.db", "workspace.search-index.sqlite"] {
        write(&user_data.join(name), "keep");
    }
    write(&user_data.join("live.sqlite-wal"), "keep wal");

    let summary = rotate_database_backups(&ledger, &user_data, 2);
    assert_eq!(summary.deleted, 3);
    assert_eq!(summary.kept, Some(2));
    assert!(recovery.exists());
    assert!(user_data.join("bak-c").exists());
    assert!(!user_data.join("bak-a").exists());
    assert!(!user_data.join("bak-b").exists());
    assert!(!staging.exists());
    for protected in [
        ledger,
        user_data.join("session-index.db"),
        user_data.join("workspace.search-index.sqlite"),
        user_data.join("live.sqlite-wal"),
    ] {
        assert!(protected.exists(), "protected file was removed");
    }
}

#[cfg(unix)]
#[test]
fn aged_files_respect_cutoff_depth_tripwires_and_symlinks() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let root = temporary.path().join("leftovers");
    let old_dir = root.join("old");
    let fresh_dir = root.join("fresh");
    fs::create_dir_all(&old_dir).expect("old dir");
    fs::create_dir_all(&fresh_dir).expect("fresh dir");
    let now = SystemTime::now();
    let old = old_dir.join("a.wav");
    let fresh = fresh_dir.join("b.wav");
    let exact = fresh_dir.join("exact.wav");
    write(&old, "old");
    write(&fresh, "fresh");
    write(&exact, "exact");
    set_mtime(&old, now - Duration::from_secs(31 * 86_400));
    set_mtime(&fresh, now - Duration::from_secs(86_400));
    set_mtime(&exact, now - Duration::from_secs(30 * 86_400));
    let protected = old_dir.join("important.sqlite-wal");
    write(&protected, "keep");
    set_mtime(&protected, now - Duration::from_secs(60 * 86_400));
    let external = temporary.path().join("external");
    fs::create_dir(&external).expect("external");
    write(&external.join("old.txt"), "do not traverse");
    std::os::unix::fs::symlink(&external, root.join("linked")).expect("symlink");

    let summary = prune_aged_files(&root, Duration::from_secs(30 * 86_400), now);
    assert_eq!(summary.deleted, 1);
    assert!(!old.exists());
    assert!(fresh.exists());
    assert!(exact.exists(), "exact-cutoff files survive");
    assert!(protected.exists());
    assert!(external.join("old.txt").exists());
    assert!(root.exists());
    assert!(!old_dir.join("a.wav").exists());
}

#[test]
fn codex_and_browser_sweeps_preserve_credentials_and_fresh_data() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let user_data = temporary.path().join("userData");
    let now = SystemTime::now();
    let live = user_data.join("codex-homes/codex-local-main");
    let dead = user_data.join("codex-homes/codex-local-max/sessions");
    fs::create_dir_all(&live).expect("live home");
    fs::create_dir_all(&dead).expect("dead home");
    write(&dead.join("x.json"), "dead");
    write(&live.join("config.toml"), "cfg");
    write(&live.join("auth.json"), "auth");
    let old_log = live.join("old.log");
    let new_log = live.join("new.log");
    write(&old_log, "x".repeat(2_000));
    write(&new_log, "y".repeat(50));
    set_mtime(&old_log, now - Duration::from_secs(5 * 86_400));
    set_mtime(&new_log, now - Duration::from_secs(8_640));
    let summary = prune_codex_homes(
        &user_data,
        CodexHousekeepingOptions {
            home_cap_bytes: 1_000,
            total_cap_bytes: 10_000,
            min_age: Duration::from_secs(86_400),
        },
        now,
    );
    assert_eq!(summary.deleted, 2);
    assert!(!user_data.join("codex-homes/codex-local-max").exists());
    assert!(live.join("config.toml").exists());
    assert!(live.join("auth.json").exists());
    assert!(new_log.exists());
    assert!(!old_log.exists());

    let old_profile = user_data.join("browser-profiles/old");
    let fresh_profile = user_data.join("browser-profiles/fresh");
    fs::create_dir_all(&old_profile).expect("old profile");
    fs::create_dir_all(&fresh_profile).expect("fresh profile");
    write(&old_profile.join("a.txt"), "x".repeat(800));
    write(&fresh_profile.join("b.txt"), "y".repeat(800));
    set_mtime(
        &old_profile.join("a.txt"),
        now - Duration::from_secs(5 * 86_400),
    );
    set_mtime(&old_profile, now - Duration::from_secs(5 * 86_400));
    set_mtime(
        &fresh_profile.join("b.txt"),
        now - Duration::from_secs(8_640),
    );
    set_mtime(&fresh_profile, now);
    let browser = prune_browser_profiles(
        &user_data,
        BrowserHousekeepingOptions {
            cap_bytes: 1_000,
            min_age: Duration::from_secs(86_400),
        },
        now,
    );
    assert_eq!(browser.deleted, 1);
    assert_eq!(browser.freed_bytes, 800);
    assert!(!old_profile.exists());
    assert!(fresh_profile.exists());
    assert!(user_data.join("browser-profiles").exists());
}

#[test]
fn housekeeping_runs_four_sweeps_without_touching_live_voice() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let user_data = temporary.path().join("userData");
    fs::create_dir_all(user_data.join("uploads")).expect("uploads");
    fs::create_dir_all(user_data.join("live-voice")).expect("live voice");
    let ledger = user_data.join("ai-terminal.sqlite");
    let stale = user_data.join("uploads/old.bin");
    let server = user_data.join("live-voice/livekit-server");
    write(&ledger, "ledger");
    write(&stale, "old");
    write(&server, "server");
    let now = SystemTime::now();
    set_mtime(&stale, now - Duration::from_secs(10 * 86_400));
    set_mtime(&server, now - Duration::from_secs(100 * 86_400));

    let summary = run_storage_housekeeping(&ledger, &user_data, now);
    assert_eq!(summary.total_deleted, 1);
    assert_eq!(summary.sweeps.len(), 4);
    assert_eq!(
        summary
            .sweeps
            .iter()
            .map(|sweep| sweep.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "aged:uploads",
            "codex-homes",
            "browser-profiles",
            "db-backups"
        ]
    );
    assert!(ledger.exists());
    assert!(server.exists());
}

fn ledger_fixture() -> Fixture {
    let mut repository = Repository::open_in_memory().expect("repository");
    let project = create_project(&mut repository, "project");
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id.clone(),
            name: "conversation".to_owned(),
            provider: "claude-official".to_owned(),
        })
        .expect("conversation");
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

fn terminal_input(project_id: &str, terminal_id: &str, summary: &str) -> AppendTerminalEventInput {
    AppendTerminalEventInput {
        project_id: project_id.to_owned(),
        terminal_id: terminal_id.to_owned(),
        event_type: TerminalEventType::Output,
        summary: summary.to_owned(),
        payload: Map::new(),
    }
}

fn event_input(conversation_id: &str, turn_id: &str, text: &str) -> AppendEventInput {
    AppendEventInput {
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        provider_session_id: None,
        turn_group_id: None,
        event_type: EventType::AssistantFinal,
        summary: "summary".to_owned(),
        payload: Map::from_iter([("text".to_owned(), Value::String(text.to_owned()))]),
    }
}

fn insert_terminal_event(
    connection: &Connection,
    project_id: &str,
    summary: &str,
    created_at: &str,
    payload: &str,
    sequence: i64,
) {
    connection
        .execute(
            "INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
             VALUES (?1, ?2, 'terminal-a', 'terminal.output', ?3, ?4, ?5, ?6)",
            params![uuid::Uuid::new_v4().to_string(), project_id, created_at, sequence, summary, payload],
        )
        .expect("terminal event");
}

fn counter_map(connection: &Connection) -> HashMap<String, i64> {
    connection
        .prepare("SELECT key, value FROM storage_counters")
        .expect("prepare counters")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query counters")
        .collect::<rusqlite::Result<HashMap<_, _>>>()
        .expect("counters")
}

fn assert_counters_match_rows(connection: &Connection) {
    let (rows, payload_length) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload_json)), 0) FROM terminal_events",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("actual counters");
    let counters = counter_map(connection);
    assert_eq!(counters["terminal_events.rows"], rows);
    assert_eq!(counters["terminal_events.payload_bytes"], payload_length);
}

fn scalar_string(connection: &Connection, sql: &str, parameter: &str) -> String {
    if parameter.is_empty() {
        connection
            .query_row(sql, [], |row| row.get(0))
            .expect("scalar string")
    } else {
        connection
            .query_row(sql, [parameter], |row| row.get(0))
            .expect("scalar string")
    }
}

fn timestamp_days_ago(days: i64) -> String {
    (Utc::now() - ChronoDuration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn write(path: &std::path::Path, contents: impl AsRef<[u8]>) {
    fs::write(path, contents).expect("write test file");
}

fn set_mtime(path: &std::path::Path, time: SystemTime) {
    #[cfg(unix)]
    let file = fs::File::open(path).expect("open test file for mtime");
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS permits directory handles.
            .open(path)
            .expect("open test file for mtime")
    };
    file.set_times(fs::FileTimes::new().set_modified(time))
        .expect("set mtime");
}

fn age_files(path: &std::path::Path, days: u64) {
    set_mtime(path, SystemTime::now() - Duration::from_secs(days * 86_400));
}

fn suffixed(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}
