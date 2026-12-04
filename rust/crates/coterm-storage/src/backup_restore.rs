use std::collections::HashMap;
use std::fs;

use coterm_contracts::dto::{CreateConversationInput, CreateProjectInput, EventType, Project};
#[cfg(unix)]
use coterm_security::PathPolicyError;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Map, json};

use crate::{
    AppDatabase, AppendEventInput, CURRENT_SCHEMA_VERSION, Repository, SqlParams, StorageError,
};

#[test]
fn backup_restore_queries_and_schema_diagnostics_match_typescript_contract() {
    let database = AppDatabase::open_in_memory().expect("database");
    database
        .run(
            "CREATE TABLE query_probe(id TEXT, enabled INTEGER, missing TEXT, payload BLOB)",
            (),
        )
        .expect("create query table");
    let named = HashMap::from_iter([
        ("$id".to_owned(), SqlValue::Text("alpha".to_owned())),
        ("$enabled".to_owned(), SqlValue::Integer(1)),
        ("$missing".to_owned(), SqlValue::Null),
        ("$unused".to_owned(), SqlValue::Text("ignored".to_owned())),
    ]);
    database
        .run(
            "INSERT INTO query_probe(id, enabled, missing, payload)
             VALUES ($id, $enabled, $missing, x'00ff')",
            named,
        )
        .expect("named insert filters an unused parameter");
    database
        .run(
            "INSERT INTO query_probe(id, enabled, missing, payload) VALUES (?, ?, ?, ?)",
            vec![
                SqlValue::Text("beta".to_owned()),
                SqlValue::Integer(0),
                SqlValue::Text("present".to_owned()),
                SqlValue::Blob(vec![1, 2]),
            ],
        )
        .expect("positional insert");

    let rows = database
        .query_all(
            "SELECT id, enabled, missing, payload FROM query_probe WHERE enabled = ? ORDER BY id",
            vec![SqlValue::Integer(1)],
        )
        .expect("query all");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], SqlValue::Text("alpha".to_owned()));
    assert_eq!(rows[0]["enabled"], SqlValue::Integer(1));
    assert_eq!(rows[0]["missing"], SqlValue::Null);
    assert_eq!(rows[0]["payload"], SqlValue::Blob(vec![0, 255]));
    let missing = database
        .query_one("SELECT id FROM query_probe WHERE id = 'missing'", ())
        .expect("query one miss");
    assert_eq!(missing, None);

    assert_eq!(
        database.schema_version().expect("schema version"),
        CURRENT_SCHEMA_VERSION
    );
    let migrations = database
        .query_all("SELECT version FROM schema_migrations ORDER BY version", ())
        .expect("migration history");
    assert_eq!(migrations.len(), 18);
    assert_eq!(migrations[17]["version"], SqlValue::Integer(18));
    let foreign_keys = database
        .query_one("PRAGMA foreign_keys", ())
        .expect("foreign key diagnostic")
        .expect("pragma row");
    assert_eq!(foreign_keys["foreign_keys"], SqlValue::Integer(1));
    let empty = SqlParams::None;
    let journal_mode = database
        .query_one("PRAGMA journal_mode", empty)
        .expect("journal diagnostic")
        .expect("journal row");
    assert_eq!(
        journal_mode["journal_mode"],
        SqlValue::Text("memory".into())
    );
}

#[test]
fn backup_restore_recent_errors_are_redacted_and_utf16_bounded() {
    let mut repository = Repository::open_in_memory().expect("repository");
    let project = create_project(&mut repository, "diagnostics");
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id,
            name: "diagnostics".to_owned(),
            provider: "claude-official".to_owned(),
        })
        .expect("conversation");
    let turn_id = repository
        .start_turn(&conversation.id, None, None)
        .expect("turn");
    repository
        .append_event(AppendEventInput {
            conversation_id: conversation.id.clone(),
            turn_id: turn_id.clone(),
            provider_session_id: None,
            turn_group_id: None,
            event_type: EventType::Error,
            summary: "Provider failed".to_owned(),
            payload: Map::from_iter([("message".to_owned(), json!("auth_token=payload-secret"))]),
        })
        .expect("secret-bearing error event");
    repository
        .append_event(AppendEventInput {
            conversation_id: conversation.id.clone(),
            turn_id,
            provider_session_id: None,
            turn_group_id: None,
            event_type: EventType::Error,
            summary: "🦀".repeat(400),
            payload: Map::new(),
        })
        .expect("Unicode error event");
    let errors = repository.list_recent_errors().expect("recent errors");
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .iter()
            .any(|error| error.encode_utf16().count() == 500)
    );
    assert!(!errors.iter().any(|error| error.contains("payload-secret")));
    assert!(errors.iter().any(|error| error.contains("[REDACTED]")));
}

#[tokio::test]
async fn backup_restore_read_only_wal_copy_preserves_source_and_allows_concurrent_writes() {
    use sha2::{Digest, Sha256};

    let temporary = tempfile::tempdir().expect("tempdir");
    let source_path = temporary.path().join("Coterm/ai-terminal.sqlite");
    fs::create_dir_all(source_path.parent().expect("source parent")).expect("source dir");
    let mut legacy = Connection::open(&source_path).expect("legacy database");
    legacy
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 100;")
        .expect("legacy WAL");
    crate::migrations::migrate_to_version(&mut legacy, 18).expect("TS schema");

    for id in ["checkpointed", "wal-only"] {
        legacy
            .execute(
                "INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at)
                 VALUES (?1, ?1, '/workspace', 0, 0, 'now', 'now')",
                [id],
            )
            .expect("legacy project");
    }

    // The ledger and WAL are user data and must remain byte-identical. An
    // already-open writer in this test process can cause read-only SQLite to
    // update transient read marks in shared -shm memory; its mtime must still
    // stay unchanged and no checkpoint or writer lock is taken by the backup.
    let fingerprint = || {
        ["", "-wal", "-shm"].map(|suffix| {
            let path = suffixed(&source_path, suffix);
            let bytes = fs::read(&path).expect("legacy sidecar");
            let modified = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .expect("legacy mtime");
            let digest = (suffix != "-shm").then(|| Sha256::digest(bytes));
            (suffix, digest, modified)
        })
    };
    let before = fingerprint();
    let destination = temporary.path().join("Coterm/ai-terminal.sqlite.importing");
    fs::create_dir_all(destination.parent().expect("destination parent")).expect("dest dir");
    let counts = crate::backup_read_only(&source_path, &destination).expect("read-only backup");
    assert_eq!(counts["projects"], 2);
    assert_eq!(fingerprint(), before);

    let imported =
        Connection::open_with_flags(&destination, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("imported ledger");
    let wal_row: String = imported
        .query_row(
            "SELECT name FROM projects WHERE id = 'wal-only'",
            [],
            |row| row.get(0),
        )
        .expect("WAL-only row survived");
    assert_eq!(wal_row, "wal-only");
    drop(imported);

    let writer = Connection::open(&source_path).expect("concurrent writer");
    writer
        .execute_batch("PRAGMA busy_timeout = 100;")
        .expect("writer timeout");
    let hooked_destination = temporary.path().join("Coterm/concurrent.sqlite");
    crate::backup::backup_read_only_with_first_step_hook(
        &source_path,
        &hooked_destination,
        || {
            writer
                .execute_batch(
                    "BEGIN IMMEDIATE;
                     INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at)
                     VALUES ('concurrent', 'concurrent', '/workspace', 0, 0, 'now', 'now');
                     COMMIT;",
                )
                .expect("read-only backup must not block a legacy writer");
        },
    )
    .expect("backup after a concurrent writer");
    let concurrent_count: i64 = writer
        .query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))
        .expect("writer count");
    assert_eq!(concurrent_count, 3);
}

#[tokio::test]
async fn backup_restore_wal_snapshot_survives_live_reader_and_restores_exact_state() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("state.sqlite");
    let backup_path = temporary.path().join("backups/backup.sqlite");
    let mut repository = Repository::open(&database_path).expect("repository");
    create_project(&mut repository, "keep");

    let mut reader = Connection::open(&database_path).expect("reader");
    reader
        .execute_batch("PRAGMA busy_timeout = 5000")
        .expect("reader timeout");
    let read_transaction = reader
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .expect("reader transaction");
    let count: i64 = read_transaction
        .query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))
        .expect("held read");
    assert_eq!(count, 1);
    repository
        .database()
        .backup(&backup_path)
        .await
        .expect("WAL backup with a live reader");
    read_transaction.rollback().expect("release reader");
    reader.close().expect("close reader");
    assert!(backup_path.exists());
    assert!(!suffixed(&backup_path, "-wal").exists());
    assert!(!suffixed(&backup_path, "-shm").exists());

    create_project(&mut repository, "remove after restore");
    assert_eq!(project_names(&repository).len(), 2);
    repository
        .database_mut()
        .restore(&backup_path)
        .await
        .expect("restore");
    assert_eq!(project_names(&repository), ["keep"]);
    assert!(suffixed(&database_path, ".before-restore").exists());
    assert!(!suffixed(&database_path, ".restore").exists());
    let journal_mode = repository
        .database()
        .query_one("PRAGMA journal_mode", ())
        .expect("journal query")
        .expect("journal row");
    assert_eq!(journal_mode["journal_mode"], SqlValue::Text("wal".into()));
}

#[tokio::test]
async fn backup_restore_validation_failure_preserves_original_database() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("state.sqlite");
    let mut repository = Repository::open(&database_path).expect("repository");
    create_project(&mut repository, "keep");
    let invalid = temporary.path().join("invalid.sqlite");
    fs::write(&invalid, b"not a sqlite database").expect("invalid backup");

    repository
        .database_mut()
        .restore(&invalid)
        .await
        .expect_err("invalid backup must fail");
    assert_eq!(project_names(&repository), ["keep"]);
    assert!(!suffixed(&database_path, ".restore").exists());

    repository
        .database_mut()
        .restore(temporary.path().join("missing.sqlite"))
        .await
        .expect_err("missing source must fail");
    assert_eq!(project_names(&repository), ["keep"]);
}

#[tokio::test]
async fn backup_restore_failed_post_swap_operation_recovers_original_database() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("state.sqlite");
    let mut repository = Repository::open(&database_path).expect("repository");
    create_project(&mut repository, "keep");
    let database = repository.database_mut();
    let staging = temporary.path().join("staged.sqlite");
    let recovery = temporary.path().join("recovery.sqlite");
    database.backup(&staging).await.expect("staged snapshot");
    database.backup(&recovery).await.expect("recovery snapshot");

    let error = database
        .replace_open_database_with(&staging, &recovery, |source, destination| {
            fs::copy(source, destination)?;
            Err(StorageError::InvalidInput("Injected post-swap failure."))
        })
        .expect_err("injected failure");
    assert_eq!(error.to_string(), "Injected post-swap failure.");
    assert_eq!(database.schema_version().expect("schema"), 18);
    assert_eq!(project_names(&repository), ["keep"]);
}

#[tokio::test]
async fn backup_restore_older_valid_backup_is_migrated_on_staging_copy() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let database_path = temporary.path().join("state.sqlite");
    let source = temporary.path().join("v17.sqlite");
    let mut old_connection = Connection::open(&source).expect("old database");
    crate::migrations::migrate_to_version(&mut old_connection, 17).expect("v17 migrations");
    old_connection
        .execute(
            "INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at)
             VALUES ('legacy', 'from v17', '/workspace', 0, 0, 'now', 'now')",
            [],
        )
        .expect("legacy row");
    old_connection.close().expect("close old database");
    assert!(fs::metadata(&source).expect("source").len() > 0);

    let mut repository = Repository::open(&database_path).expect("repository");
    create_project(&mut repository, "remove after restore");
    repository
        .database_mut()
        .restore(&source)
        .await
        .expect("restore v17 backup");
    assert_eq!(project_names(&repository), ["from v17"]);
    assert_eq!(repository.database().schema_version().expect("schema"), 18);
    // Validation never migrates the user-selected source in place.
    let source = Connection::open(&source).expect("source connection");
    let source_version: i64 = source
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("source version");
    assert_eq!(source_version, 17);
}

#[cfg(unix)]
#[tokio::test]
async fn backup_restore_rejects_symlink_destination_escape() {
    use std::os::unix::fs::symlink;

    let temporary = tempfile::tempdir().expect("tempdir");
    let outside = tempfile::tempdir().expect("outside");
    let outside_backup = outside.path().join("outside.sqlite");
    fs::write(&outside_backup, b"do not overwrite").expect("outside sentinel");
    let database = AppDatabase::open(temporary.path().join("state.sqlite")).expect("database");
    let link = temporary.path().join("backup-link.sqlite");
    symlink(&outside_backup, &link).expect("symlink");

    let error = database.backup(&link).await.expect_err("symlink escape");
    assert!(matches!(
        error,
        StorageError::Path(PathPolicyError::OutsideWorkspace)
    ));
    assert_eq!(
        fs::read(&outside_backup).expect("outside contents"),
        b"do not overwrite"
    );
}

#[tokio::test]
async fn backup_restore_refuses_to_delete_active_database_as_destination() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("state.sqlite");
    let database = AppDatabase::open(&path).expect("database");
    let error = database.backup(&path).await.expect_err("same path");
    assert_eq!(
        error.to_string(),
        "Backup destination must differ from the active database."
    );
    assert!(path.exists());
    assert_eq!(database.schema_version().expect("schema"), 18);
}

fn suffixed(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

fn create_project(repository: &mut Repository, name: &str) -> Project {
    repository
        .create_project(CreateProjectInput {
            name: name.to_owned(),
            workspace_path: "/workspace".to_owned(),
        })
        .expect("project")
}

fn project_names(repository: &Repository) -> Vec<String> {
    repository
        .list_projects()
        .expect("projects")
        .into_iter()
        .map(|project| project.name)
        .collect()
}
