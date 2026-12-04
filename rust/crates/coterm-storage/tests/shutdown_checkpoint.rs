//! A clean quit must leave every committed row in the main database file and
//! a truncated WAL, so nothing depends on the `-wal` sidecar after exit.

use coterm_storage::Repository;
use tempfile::TempDir;

#[test]
fn checkpoint_wal_moves_committed_rows_into_the_main_file_and_truncates_the_wal() {
    let directory = TempDir::new().expect("temp dir");
    let path = directory.path().join("ai-terminal.sqlite");
    let wal = directory.path().join("ai-terminal.sqlite-wal");
    let repository = Repository::open(&path).expect("open ledger");
    for index in 0..200 {
        repository
            .database()
            .connection()
            .execute(
                "INSERT OR REPLACE INTO settings (key, value_json, updated_at) VALUES (?1, ?2, '2026-11-23T00:00:00.000Z')",
                (format!("shutdown-test-{index}"), format!("{{\"n\":{index}}}")),
            )
            .expect("write row");
    }
    let before = std::fs::metadata(&wal).expect("wal exists").len();
    assert!(before > 0, "writes should be sitting in the WAL first");

    repository.checkpoint_wal().expect("checkpoint");
    assert_eq!(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
    drop(repository);

    // Reopen from the main file alone: the WAL sidecar is gone or empty.
    let _ = std::fs::remove_file(&wal);
    let reopened = Repository::open(&path).expect("reopen ledger");
    let count: i64 = reopened
        .database()
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM settings WHERE key LIKE 'shutdown-test-%'",
            [],
            |row| row.get(0),
        )
        .expect("count rows");
    assert_eq!(count, 200);
}
