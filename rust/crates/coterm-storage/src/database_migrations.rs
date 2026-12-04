use std::collections::HashMap;

use rusqlite::{Connection, params};
use serde_json::Value;

use crate::migrations::{CURRENT_SCHEMA_VERSION, migrate, migrate_to_version, schema_version};
use crate::{AppDatabase, StorageError};

#[test]
fn fresh_database_has_wal_pragmas_and_complete_v18_schema() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("nested").join("coterm.sqlite");
    let mut database = AppDatabase::open(&path).expect("open database");
    assert!(path.exists());
    assert_eq!(database.schema_version().expect("schema version"), 18);
    assert_eq!(CURRENT_SCHEMA_VERSION, 18);

    let connection = database.connection();
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(journal_mode, "wal");
    assert_eq!(pragma_i64(connection, "foreign_keys"), 1);
    assert_eq!(pragma_i64(connection, "busy_timeout"), 5000);
    // The app ledger uses schema_migrations, not the search index's user_version.
    assert_eq!(pragma_i64(connection, "user_version"), 0);

    let versions = integer_column(
        connection,
        "SELECT version FROM schema_migrations ORDER BY version",
    );
    assert_eq!(versions, (1..=18).collect::<Vec<_>>());
    let applied_at: String = connection
        .query_row(
            "SELECT applied_at FROM schema_migrations WHERE version = 18",
            [],
            |row| row.get(0),
        )
        .expect("migration timestamp");
    assert!(applied_at.ends_with('Z'));

    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .expect("prepare table list");
    let tables = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query tables")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("table names");
    assert_eq!(
        tables,
        [
            "agentapi_workflow_steps",
            "agentapi_workflows",
            "attachments",
            "chairman_syntheses",
            "checkpoint_restores",
            "checkpoints",
            "conversations",
            "events",
            "handoffs",
            "peer_reviews",
            "projects",
            "provider_sessions",
            "schema_migrations",
            "settings",
            "storage_counters",
            "terminal_events",
            "terminal_handoffs",
            "terminal_panes",
            "terminal_workspaces",
            "turn_group_members",
            "turn_groups",
            "turns",
            "voice_sessions",
            "voice_turns",
            "worktrees",
        ]
    );

    // Reopening is idempotent and does not rewrite migration history.
    drop(statement);
    let connection = database.connection_mut();
    migrate(connection).expect("idempotent migrations");
    let applied_at_after: String = connection
        .query_row(
            "SELECT applied_at FROM schema_migrations WHERE version = 18",
            [],
            |row| row.get(0),
        )
        .expect("migration timestamp after replay");
    assert_eq!(applied_at_after, applied_at);
    database.close().expect("close database");
}

#[test]
fn transactions_commit_rollback_and_leave_connection_usable() {
    let mut database = AppDatabase::open_in_memory().expect("memory database");
    database
        .transaction(|transaction| {
            transaction.execute(
                "INSERT INTO settings(key, value_json, updated_at) VALUES ('committed', '{}', 'now')",
                [],
            )?;
            Ok(())
        })
        .expect("commit transaction");

    let failure: crate::Result<()> = database.transaction(|transaction| {
        transaction.execute(
            "INSERT INTO settings(key, value_json, updated_at) VALUES ('rolled-back', '{}', 'now')",
            [],
        )?;
        transaction.execute(
            "INSERT INTO conversations(id, project_id, name, active_provider, created_at, updated_at)
             VALUES ('orphan', 'missing-project', 'bad', 'claude', 'now', 'now')",
            [],
        )?;
        Ok(())
    });
    assert!(matches!(failure, Err(StorageError::Sqlite(_))));
    assert_eq!(setting_count(database.connection(), "rolled-back"), 0);
    assert_eq!(setting_count(database.connection(), "committed"), 1);

    database
        .transaction(|transaction| {
            transaction.execute(
                "INSERT INTO settings(key, value_json, updated_at) VALUES ('after-error', '{}', 'now')",
                [],
            )?;
            Ok(())
        })
        .expect("transaction after rollback");
    assert_eq!(setting_count(database.connection(), "after-error"), 1);
}

#[test]
fn failed_migration_rolls_back_only_the_current_version() {
    let mut connection = Connection::open_in_memory().expect("memory connection");
    migrate_to_version(&mut connection, 6).expect("migrations through v6");
    connection
        .execute_batch("ALTER TABLE conversations ADD COLUMN continued_from_conversation_id TEXT")
        .expect("make v7 fail partway through");

    migrate(&mut connection).expect_err("v7 must reject a duplicate column");
    assert_eq!(schema_version(&connection).expect("schema version"), 6);
    assert!(!has_column(
        &connection,
        "conversations",
        "primary_provider"
    ));
    // The pre-existing conflicting column remains, but v7's earlier ALTER rolls back.
    assert!(has_column(
        &connection,
        "conversations",
        "continued_from_conversation_id"
    ));
    assert_eq!(
        integer_column(
            &connection,
            "SELECT version FROM schema_migrations ORDER BY version"
        ),
        vec![1, 2, 3, 4, 5, 6]
    );
}

#[test]
fn data_migrations_rewrite_scrub_order_and_seed_counters() {
    let mut connection = Connection::open_in_memory().expect("memory connection");
    migrate_to_version(&mut connection, 5).expect("migrations through v5");
    insert_project(&connection, "ordinary", 0, 0, "2024-01-01");
    insert_project(&connection, "pinned", 1, 0, "2020-01-01");
    insert_project(&connection, "recent", 0, 0, "2025-01-01");
    insert_project(&connection, "archived", 0, 1, "2026-01-01");
    connection
        .execute(
            "INSERT INTO conversations(id, project_id, name, active_provider, created_at, updated_at)
             VALUES ('conversation', 'ordinary', 'Chat', 'claude-local-deep', 'now', 'now')",
            [],
        )
        .expect("legacy conversation");
    connection
        .execute(
            "INSERT INTO handoffs(id, conversation_id, source_profile, target_profile, packet_json, created_at)
             VALUES ('handoff', 'conversation', 'claude-local-deep', 'claude-local-deep', '{\"profile\":\"claude-local-deep\"}', 'now')",
            [],
        )
        .expect("legacy handoff");
    connection
        .execute(
            "INSERT INTO turn_groups(id, conversation_id, type, status, chairman, created_at)
             VALUES ('group', 'conversation', 'council', 'completed', 'deepseek', 'now')",
            [],
        )
        .expect("legacy turn group");
    connection
        .execute(
            "INSERT INTO settings(key, value_json, updated_at) VALUES ('app', ?1, 'now')",
            [r#"{"profile":"claude-local-deep","retention":{"pruneOnStart":false,"days":7}}"#],
        )
        .expect("legacy settings");

    migrate_to_version(&mut connection, 8).expect("migrations through v8");
    connection
        .execute(
            "INSERT INTO turns(id, conversation_id, status, started_at)
             VALUES ('turn', 'conversation', 'completed', 'now')",
            [],
        )
        .expect("turn");
    connection
        .execute(
            "INSERT INTO events(id, conversation_id, turn_id, type, created_at, sequence, summary, payload_json)
             VALUES ('event', 'conversation', 'turn', 'message', 'now', 1, 'FOO=ordinary-private-value', '{\"path\":\"/home/person/project\"}')",
            [],
        )
        .expect("secret-bearing chat event");
    connection
        .execute(
            "INSERT INTO terminal_panes(id, project_id, profile, title, cwd, cols, rows, scrollback, updated_at)
             VALUES ('pane', 'ordinary', 'bash', 'Terminal', '/home/person/project', 80, 24, 'FOO=ordinary-private-value', 'now')",
            [],
        )
        .expect("secret-bearing terminal pane");
    insert_terminal_event_batch(&mut connection, 501);

    migrate(&mut connection).expect("migrations through v18");
    assert_eq!(schema_version(&connection).expect("schema version"), 18);
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT active_provider FROM conversations WHERE id = 'conversation'"
        ),
        "claude-local-main"
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT primary_provider FROM conversations WHERE id = 'conversation'"
        ),
        "claude-local-main"
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT packet_json FROM handoffs WHERE id = 'handoff'"
        ),
        r#"{"profile":"claude-local-main"}"#
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT chairman FROM turn_groups WHERE id = 'group'"
        ),
        "glm"
    );

    let last_terminal = scalar_string(
        &connection,
        "SELECT summary || '|' || payload_json FROM terminal_events WHERE id = 'terminal-500'",
    );
    assert!(!last_terminal.contains("ordinary-private-value"));
    assert!(last_terminal.contains("[REDACTED]"));
    assert_eq!(
        scalar_string(&connection, "SELECT summary FROM events WHERE id = 'event'"),
        "FOO=[REDACTED]"
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT payload_json FROM events WHERE id = 'event'"
        ),
        r#"{"path":"~/project"}"#
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT cwd FROM terminal_panes WHERE id = 'pane'"
        ),
        "~/project"
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT scrollback FROM terminal_panes WHERE id = 'pane'"
        ),
        "FOO=[REDACTED]"
    );

    let settings: Value = serde_json::from_str(&scalar_string(
        &connection,
        "SELECT value_json FROM settings WHERE key = 'app'",
    ))
    .expect("settings JSON");
    assert_eq!(settings["profile"], "claude-local-main");
    assert_eq!(settings["retention"]["pruneOnStart"], true);
    assert_eq!(settings["retention"]["days"], 7);

    let project_orders = string_i64_map(&connection, "SELECT id, project_order FROM projects");
    assert_eq!(project_orders["pinned"], 0);
    assert_eq!(project_orders["recent"], 1);
    assert_eq!(project_orders["ordinary"], 2);
    assert_eq!(project_orders["archived"], 0);

    assert_counters_match_rows(&connection, 501);
    // v9 is a one-time historical scrub, not redaction on every subsequent open.
    connection
        .execute(
            "INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
             VALUES ('after-migration', 'ordinary', 'terminal', 'output', 'now', 999, 'FOO=new-private-value', '{}')",
            [],
        )
        .expect("post-migration event");
    migrate(&mut connection).expect("idempotent migration");
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT summary FROM terminal_events WHERE id = 'after-migration'"
        ),
        "FOO=new-private-value"
    );
    connection
        .execute("DELETE FROM terminal_events WHERE id = 'terminal-0'", [])
        .expect("delete through counter trigger");
    assert_counters_match_rows(&connection, 501);
}

#[test]
fn handoff_rebuild_preserves_rows_and_accepts_screen_snapshots() {
    let mut connection = Connection::open_in_memory().expect("memory connection");
    migrate_to_version(&mut connection, 12).expect("migrations through v12");
    insert_handoff(&connection, "before", "mixed");
    migrate(&mut connection).expect("migrations through v18");
    insert_handoff(&connection, "screen", "screen-snapshot");
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT source_kind FROM terminal_handoffs WHERE id = 'before'"
        ),
        "mixed"
    );
    assert_eq!(
        scalar_string(
            &connection,
            "SELECT source_kind FROM terminal_handoffs WHERE id = 'screen'"
        ),
        "screen-snapshot"
    );
}

fn pragma_i64(connection: &Connection, name: &str) -> i64 {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .expect("integer pragma")
}

fn integer_column(connection: &Connection, sql: &str) -> Vec<i64> {
    connection
        .prepare(sql)
        .expect("prepare integer query")
        .query_map([], |row| row.get(0))
        .expect("integer query")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("integer rows")
}

fn scalar_string(connection: &Connection, sql: &str) -> String {
    connection
        .query_row(sql, [], |row| row.get(0))
        .expect("string scalar")
}

fn setting_count(connection: &Connection, key: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM settings WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("setting count")
}

fn has_column(connection: &Connection, table: &str, column: &str) -> bool {
    connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare table info")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("table info")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("columns")
        .contains(&column.to_owned())
}

fn insert_project(connection: &Connection, id: &str, pinned: i64, archived: i64, updated: &str) {
    connection
        .execute(
            "INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at)
             VALUES (?1, ?1, '/workspace', ?2, ?3, 'now', ?4)",
            params![id, pinned, archived, updated],
        )
        .expect("project");
}

fn insert_terminal_event_batch(connection: &mut Connection, count: usize) {
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("event batch transaction");
    for index in 0..count {
        let summary = if index + 1 == count {
            "FOO=ordinary-private-value"
        } else {
            "safe output"
        };
        transaction
            .execute(
                "INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
                 VALUES (?1, 'ordinary', 'terminal', 'output', 'now', ?2, ?3, ?4)",
                params![format!("terminal-{index}"), index as i64, summary, format!("{{\"index\":{index}}}")],
            )
            .expect("terminal event");
    }
    transaction.commit().expect("commit event batch");
}

fn string_i64_map(connection: &Connection, sql: &str) -> HashMap<String, i64> {
    connection
        .prepare(sql)
        .expect("prepare map query")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("map query")
        .collect::<rusqlite::Result<HashMap<_, _>>>()
        .expect("map rows")
}

fn assert_counters_match_rows(connection: &Connection, expected_rows: i64) {
    let (row_count, payload_length): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload_json)), 0) FROM terminal_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("actual counters");
    assert_eq!(row_count, expected_rows);
    let counters = string_i64_map(connection, "SELECT key, value FROM storage_counters");
    assert_eq!(counters["terminal_events.rows"], row_count);
    assert_eq!(counters["terminal_events.payload_bytes"], payload_length);
}

fn insert_handoff(connection: &Connection, id: &str, source_kind: &str) {
    connection
        .execute(
            "INSERT INTO terminal_handoffs(
                id, source_session_hash, idempotency_key, request_fingerprint,
                packet_json, source_kind, summarizer_profile, input_bytes,
                packet_bytes, token_estimate, created_at
             ) VALUES (?1, 'hash', ?1, 'fingerprint', '{}', ?2, 'deterministic', 0, 2, 0, 'now')",
            params![id, source_kind],
        )
        .expect("terminal handoff");
}
