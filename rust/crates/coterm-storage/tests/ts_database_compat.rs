use std::fs;
use std::path::{Path, PathBuf};

use coterm_storage::{AppDatabase, CURRENT_SCHEMA_VERSION};
use rusqlite::Connection;
use serde_json::Value;

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/storage/ts-v17.sqlite")
}

#[test]
fn rust_reads_and_continues_migrating_a_typescript_v17_database() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 18);
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("ts-v17.sqlite");
    fs::copy(fixture_path(), &database_path).expect("copy public TS fixture");

    // Inspect the TS artifact before AppDatabase::open automatically migrates it.
    let fixture = Connection::open(&database_path).expect("open copied TS fixture directly");
    assert_eq!(pragma_i64(&fixture, "user_version"), 0);
    assert_eq!(schema_version(&fixture), 17);
    assert_eq!(migration_versions(&fixture), (1..=17).collect::<Vec<_>>());
    assert_eq!(string_pragma(&fixture, "journal_mode"), "wal");
    assert!(!has_schema_object(&fixture, "table", "storage_counters"));
    assert!(has_schema_object(&fixture, "table", "voice_sessions"));
    assert!(has_schema_object(
        &fixture,
        "index",
        "events_conversation_sequence_unique"
    ));
    let fixture_tables = table_names(&fixture);
    assert_eq!(fixture_tables.len(), 24);
    assert!(has_column(&fixture, "projects", "project_order"));
    assert!(has_column(
        &fixture,
        "conversations",
        "handoff_source_conversation_id"
    ));
    assert!(has_column(&fixture, "terminal_panes", "last_exit_code"));
    fixture.close().expect("close direct TS fixture connection");

    let mut database = AppDatabase::open(&database_path).expect("Rust opens and migrates TS DB");
    assert_eq!(database.schema_version().expect("schema version"), 18);
    let connection = database.connection();
    assert_eq!(migration_versions(connection), (1..=18).collect::<Vec<_>>());
    // Coterm's ledger version lives in schema_migrations; SQLite user_version is
    // reserved for the separate search index and must remain untouched.
    assert_eq!(pragma_i64(connection, "user_version"), 0);
    assert_eq!(pragma_i64(connection, "foreign_keys"), 1);
    assert_eq!(pragma_i64(connection, "busy_timeout"), 5000);
    assert_eq!(string_pragma(connection, "journal_mode"), "wal");
    assert!(has_schema_object(connection, "table", "storage_counters"));
    assert!(has_schema_object(
        connection,
        "trigger",
        "terminal_events_counter_after_insert"
    ));
    assert!(has_schema_object(
        connection,
        "trigger",
        "terminal_events_counter_after_delete"
    ));
    let mut migrated_tables = table_names(connection);
    migrated_tables.retain(|table| table != "storage_counters");
    assert_eq!(migrated_tables, fixture_tables);

    assert_eq!(
        query_string(
            connection,
            "SELECT name || '|' || workspace_path || '|' || project_order FROM projects WHERE id = 'fixture-project'"
        ),
        "TS 相容性|/workspace/coterm-fixture|3"
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT name || '|' || active_provider FROM conversations WHERE id = 'fixture-conversation'"
        ),
        "既有繁中對話|claude-local-main"
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT summary || '|' || payload_json FROM events WHERE id = 'fixture-event'"
        ),
        r#"TS event 保存成功|{"text":"哈囉，Rust 🦀","sequence":0}"#
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT title || '|' || scrollback FROM terminal_panes WHERE id = 'fixture-pane'"
        ),
        "既有終端機|輸出：你好 🦀"
    );
    let settings: Value = serde_json::from_str(&query_string(
        connection,
        "SELECT value_json FROM settings WHERE key = 'app'",
    ))
    .expect("settings JSON");
    assert_eq!(settings["locale"], "zh-TW");
    assert_eq!(settings["retention"]["pruneOnStart"], true);

    let (terminal_rows, payload_bytes): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload_json)), 0) FROM terminal_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("existing terminal rows");
    assert_eq!(terminal_rows, 2);
    assert_counter(connection, "terminal_events.rows", terminal_rows);
    assert_counter(connection, "terminal_events.payload_bytes", payload_bytes);

    // The migration-added triggers must work for writes made after the TS handoff.
    database
        .transaction(|transaction| {
            transaction.execute(
                "INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
                 VALUES ('rust-after-ts', 'fixture-project', 'fixture-pane', 'output', '2024-01-03T00:00:00.000Z', 2, 'rust', '{\"from\":\"Rust 🦀\"}')",
                [],
            )?;
            Ok(())
        })
        .expect("write through migrated TS database");
    assert_counter(database.connection(), "terminal_events.rows", 3);
    assert_counter(
        database.connection(),
        "terminal_events.payload_bytes",
        payload_bytes
            + i64::try_from("{\"from\":\"Rust 🦀\"}".chars().count())
                .expect("SQLite LENGTH counts Unicode characters for TEXT"),
    );
    database.close().expect("close migrated TS DB");
}

#[test]
fn rust_repairs_legacy_agentapi_workflow_tables_without_a_new_schema_version() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("ts-v18-agentapi.sqlite");
    fs::copy(fixture_path(), &database_path).expect("copy public TS fixture");
    let legacy = Connection::open(&database_path).expect("open TS fixture");
    apply_typescript_v18(&legacy);
    legacy
        .execute_batch(
            "ALTER TABLE agentapi_workflows RENAME TO agentapi_workflows;
             ALTER TABLE agentapi_workflow_steps RENAME TO agentapi_workflow_steps;
             DROP INDEX agentapi_workflows_state;
             DROP INDEX agentapi_steps_workflow;
             CREATE INDEX agentapi_workflows_state ON agentapi_workflows(state, updated_at);
             CREATE INDEX agentapi_steps_workflow ON agentapi_workflow_steps(workflow_id, created_at);
             INSERT INTO agentapi_workflows(
               id, project_id, task, idempotency_key, implementer, reviewer, state, created_at, updated_at
             ) VALUES (
               'legacy-workflow', 'fixture-project', 'preserved task', 'legacy-key',
               'claude-local-main', 'codex-local-main', 'ready_for_human_review', 'now', 'now'
             );
             INSERT INTO agentapi_workflow_steps(
               id, workflow_id, kind, attempt, idempotency_key, status, created_at
             ) VALUES (
               'legacy-step', 'legacy-workflow', 'review_wait', 1, 'legacy-step-key', 'completed', 'now'
             );",
        )
        .expect("shape fixture like the legacy Electron ledger");
    legacy.close().expect("close legacy fixture");

    let database = AppDatabase::open(&database_path).expect("repair legacy Electron copy");
    let connection = database.connection();
    assert_eq!(migration_versions(connection), (1..=18).collect::<Vec<_>>());
    for legacy_name in [
        "agentapi_workflows",
        "agentapi_workflow_steps",
        "agentapi_workflows_state",
        "agentapi_steps_workflow",
    ] {
        assert!(
            !has_any_schema_object(connection, legacy_name),
            "legacy object remains: {legacy_name}"
        );
    }
    for (kind, name) in [
        ("table", "agentapi_workflows"),
        ("table", "agentapi_workflow_steps"),
        ("index", "agentapi_workflows_state"),
        ("index", "agentapi_steps_workflow"),
    ] {
        assert!(has_schema_object(connection, kind, name));
    }
    assert_eq!(
        query_string(
            connection,
            "SELECT task FROM agentapi_workflows WHERE id = 'legacy-workflow'"
        ),
        "preserved task"
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT status FROM agentapi_workflow_steps WHERE id = 'legacy-step'"
        ),
        "completed"
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT \"table\" FROM pragma_foreign_key_list('agentapi_workflow_steps') WHERE \"from\" = 'workflow_id'"
        ),
        "agentapi_workflows"
    );
    assert_eq!(
        query_string(
            connection,
            "SELECT CAST(COUNT(*) AS TEXT) FROM pragma_foreign_key_check"
        ),
        "0"
    );
    database.close().expect("close repaired database");

    let reopened = AppDatabase::open(&database_path).expect("idempotent reopen");
    assert_eq!(reopened.schema_version().expect("schema version"), 18);
    assert_eq!(
        migration_versions(reopened.connection()),
        (1..=18).collect::<Vec<_>>()
    );
    assert_eq!(
        query_string(
            reopened.connection(),
            "SELECT task FROM agentapi_workflows WHERE id = 'legacy-workflow'"
        ),
        "preserved task"
    );
    reopened.close().expect("close reopened database");
}

#[test]
fn rust_compat_repair_creates_workflow_tables_when_v18_has_neither_spelling() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("ts-v18-no-workflows.sqlite");
    fs::copy(fixture_path(), &database_path).expect("copy public TS fixture");
    let legacy = Connection::open(&database_path).expect("open TS fixture");
    apply_typescript_v18(&legacy);
    legacy
        .execute_batch(
            "DROP TABLE agentapi_workflow_steps;
             DROP TABLE agentapi_workflows;",
        )
        .expect("remove workflow feature tables");
    legacy.close().expect("close fixture");

    let database = AppDatabase::open(&database_path).expect("recreate optional workflow tables");
    for (kind, name) in [
        ("table", "agentapi_workflows"),
        ("table", "agentapi_workflow_steps"),
        ("index", "agentapi_workflows_state"),
        ("index", "agentapi_steps_workflow"),
    ] {
        assert!(has_schema_object(database.connection(), kind, name));
    }
    assert_eq!(
        migration_versions(database.connection()),
        (1..=18).collect::<Vec<_>>()
    );
    database.close().expect("close database");
}

fn apply_typescript_v18(connection: &Connection) {
    connection
        .execute_batch(
            "CREATE TABLE storage_counters (
               key TEXT PRIMARY KEY,
               value INTEGER NOT NULL
             );
             INSERT INTO storage_counters(key, value)
               SELECT 'terminal_events.rows', COUNT(*) FROM terminal_events;
             INSERT INTO storage_counters(key, value)
               SELECT 'terminal_events.payload_bytes', COALESCE(SUM(LENGTH(payload_json)), 0) FROM terminal_events;
             CREATE TRIGGER terminal_events_counter_after_insert
               AFTER INSERT ON terminal_events BEGIN
                 UPDATE storage_counters SET value = value + 1 WHERE key = 'terminal_events.rows';
                 UPDATE storage_counters SET value = value + LENGTH(NEW.payload_json) WHERE key = 'terminal_events.payload_bytes';
               END;
             CREATE TRIGGER terminal_events_counter_after_delete
               AFTER DELETE ON terminal_events BEGIN
                 UPDATE storage_counters SET value = value - 1 WHERE key = 'terminal_events.rows';
                 UPDATE storage_counters SET value = value - LENGTH(OLD.payload_json) WHERE key = 'terminal_events.payload_bytes';
               END;
             INSERT INTO schema_migrations(version, applied_at) VALUES (18, '2024-01-03T00:00:00.000Z');",
        )
        .expect("apply TS v18 schema");
}

fn has_any_schema_object(connection: &Connection, name: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )
        .expect("schema object existence")
}

fn migration_versions(connection: &Connection) -> Vec<i64> {
    connection
        .prepare("SELECT version FROM schema_migrations ORDER BY version")
        .expect("prepare versions")
        .query_map([], |row| row.get(0))
        .expect("query versions")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("migration versions")
}

fn schema_version(connection: &Connection) -> i64 {
    connection
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .expect("schema version")
}

fn pragma_i64(connection: &Connection, name: &str) -> i64 {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .expect("integer pragma")
}

fn string_pragma(connection: &Connection, name: &str) -> String {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .expect("string pragma")
}

fn table_names(connection: &Connection) -> Vec<String> {
    connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .expect("prepare tables")
        .query_map([], |row| row.get(0))
        .expect("query tables")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("table names")
}

fn has_schema_object(connection: &Connection, kind: &str, name: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2)",
            [kind, name],
            |row| row.get(0),
        )
        .expect("schema object existence")
}

fn has_column(connection: &Connection, table: &str, column: &str) -> bool {
    connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare columns")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query columns")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("column names")
        .contains(&column.to_owned())
}

fn query_string(connection: &Connection, sql: &str) -> String {
    connection
        .query_row(sql, [], |row| row.get(0))
        .expect("string query")
}

fn assert_counter(connection: &Connection, key: &str, expected: i64) {
    let actual = connection
        .query_row(
            "SELECT value FROM storage_counters WHERE key = ?1",
            [key],
            |row| row.get::<_, i64>(0),
        )
        .expect("storage counter");
    assert_eq!(actual, expected, "counter {key}");
}
