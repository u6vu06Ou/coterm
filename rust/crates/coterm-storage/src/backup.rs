use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use coterm_security::{
    PathPolicyOptions, assert_allowed_path, assert_existing_path, canonical_path,
};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};

use crate::{AppDatabase, Result, StorageError, migrations::CURRENT_SCHEMA_VERSION};

const RESTORE_INCOMPLETE: &str = "Backup schema is incomplete.";
const LEGACY_ROW_TABLES: [&str; 6] = [
    "projects",
    "conversations",
    "turns",
    "events",
    "terminal_events",
    "settings",
];

/// Copy committed SQLite state, including an active WAL, without ever opening
/// the source read-write. The destination must be a new file in the final app's
/// own directory; the caller owns staging cleanup and atomic installation.
///
/// This is deliberately separate from [`AppDatabase`]: no migrations, pragmas,
/// checkpoints, or journal-mode changes run on the legacy source.
pub fn backup_read_only(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> Result<BTreeMap<String, u64>> {
    backup_read_only_inner(source.as_ref(), destination.as_ref(), || {})
}

#[cfg(test)]
pub(crate) fn backup_read_only_with_first_step_hook(
    source: &Path,
    destination: &Path,
    after_first_step: impl FnOnce(),
) -> Result<BTreeMap<String, u64>> {
    backup_read_only_inner(source, destination, after_first_step)
}

/// Remove the Electron bearer token from the staged copy, never its source.
/// Other Agent API settings survive; normal Rust startup creates a fresh token.
pub fn reset_imported_agent_token(staged_copy: impl AsRef<Path>) -> Result<()> {
    let connection = Connection::open(staged_copy)?;
    // The backup inherits the source's WAL header. Convert only the disposable
    // copy to rollback journaling so installation never needs sidecar files.
    connection.execute_batch(
        "PRAGMA journal_mode = DELETE;
         UPDATE settings
         SET value_json = json_set(value_json, '$.agentApi.token', '')
         WHERE key = 'app' AND json_valid(value_json);",
    )?;
    Ok(())
}

fn backup_read_only_inner(
    source: &Path,
    destination: &Path,
    after_first_step: impl FnOnce(),
) -> Result<BTreeMap<String, u64>> {
    let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let destination_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    drop(destination_file);
    let mut destination = Connection::open_with_flags(
        destination,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    {
        let backup = Backup::new(&source, &mut destination)?;
        backup.step(1)?;
        after_first_step();
        backup.run_to_completion(1_024, Duration::from_millis(20), None)?;
    }

    let mut row_counts = BTreeMap::new();
    for table in LEGACY_ROW_TABLES {
        let count = destination.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get::<_, u64>(0)
        })?;
        row_counts.insert(table.to_owned(), count);
    }
    Ok(row_counts)
}

impl AppDatabase {
    /// Create a consistent single-file snapshot while readers and writers remain active.
    pub async fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = allowed_backup_destination(destination.as_ref()).await?;
        if let (Some(destination), Some(active)) = (
            canonical_path(&destination).ok(),
            canonical_path(self.path()).ok(),
        ) && destination == active
        {
            return Err(StorageError::InvalidInput(
                "Backup destination must differ from the active database.",
            ));
        }
        remove_file_if_exists(&destination)?;
        self.vacuum_into(&destination).await
    }

    /// Validate and restore a local backup, retaining a recovery snapshot of the active ledger.
    ///
    /// The source follows the same user-initiated existing-path policy as desktop OS integration.
    /// Validation and migration happen only on a staging copy; a failed validation never closes or
    /// modifies the active database. Any failure after the file swap restores the recovery copy.
    pub async fn restore(&mut self, source: impl AsRef<Path>) -> Result<()> {
        let source = assert_existing_path(path_text(source.as_ref())?).await?;
        let staging = suffixed_path(self.path(), ".restore");
        if source == staging || canonical_path(&staging).ok().as_ref() == Some(&source) {
            return Err(StorageError::InvalidInput(
                "Restore source cannot be the database staging file.",
            ));
        }
        let recovery = suffixed_path(self.path(), ".before-restore");

        remove_sidecars(&staging)?;
        remove_file_if_exists(&staging)?;
        let result = self
            .restore_from_staging(&source, &staging, &recovery)
            .await;
        let cleanup = (|| {
            remove_sidecars(&staging)?;
            remove_file_if_exists(&staging)
        })();
        match (result, cleanup) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    async fn restore_from_staging(
        &mut self,
        source: &Path,
        staging: &Path,
        recovery: &Path,
    ) -> Result<()> {
        fs::copy(source, staging)?;
        let validation = (|| {
            let validation = AppDatabase::open(staging)?;
            let schema_version = validation.schema_version()?;
            validation.close()?;
            if schema_version < CURRENT_SCHEMA_VERSION {
                return Err(StorageError::InvalidInput(RESTORE_INCOMPLETE));
            }
            Ok(())
        })();
        remove_sidecars(staging)?;
        validation?;

        remove_file_if_exists(recovery)?;
        self.vacuum_into(recovery).await?;
        self.replace_open_database(staging, recovery)
    }

    async fn vacuum_into(&self, destination: &Path) -> Result<()> {
        for attempt in 1..=5 {
            match self
                .connection()
                .prepare("VACUUM INTO ?1")?
                .execute([path_text(destination)?])
            {
                Ok(_) => return Ok(()),
                Err(error) => {
                    let busy = error.to_string().to_lowercase();
                    if !(busy.contains("busy") || busy.contains("locked")) || attempt == 5 {
                        return Err(error.into());
                    }
                    tokio::time::sleep(Duration::from_millis(50 * attempt)).await;
                }
            }
        }
        unreachable!("the retry loop returns on success or the final failure")
    }

    fn replace_open_database(&mut self, staging: &Path, recovery: &Path) -> Result<()> {
        self.replace_open_database_with(staging, recovery, |source, destination| {
            fs::copy(source, destination)?;
            Ok(())
        })
    }

    /// Kept internal so storage tests can inject a failed post-swap operation without production
    /// fault switches. All restore rollback behavior is exercised through this same routine.
    pub(crate) fn replace_open_database_with(
        &mut self,
        staging: &Path,
        recovery: &Path,
        install: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        self.close_active_connection()?;
        let replacement = (|| {
            remove_sidecars(self.path())?;
            install(staging, self.path())?;
            // Old WAL/SHM/journal files must never be replayed onto the restored file.
            remove_sidecars(self.path())?;
            self.reopen_active_connection()
        })();

        match replacement {
            Ok(()) => Ok(()),
            Err(restore_error) => {
                let rollback = (|| {
                    // This also covers a failure after the replacement database was opened.
                    self.close_active_connection()?;
                    remove_sidecars(self.path())?;
                    fs::copy(recovery, self.path())?;
                    remove_sidecars(self.path())?;
                    self.reopen_active_connection()
                })();
                match rollback {
                    Ok(()) => Err(restore_error),
                    Err(rollback_error) => Err(rollback_error),
                }
            }
        }
    }

    fn close_active_connection(&mut self) -> Result<()> {
        let placeholder = Connection::open_in_memory()?;
        let active = std::mem::replace(&mut self.connection, placeholder);
        active
            .close()
            .map_err(|(_connection, error)| StorageError::Sqlite(error))
    }

    fn reopen_active_connection(&mut self) -> Result<()> {
        let reopened = AppDatabase::open(self.path())?;
        let placeholder = std::mem::replace(&mut self.connection, reopened.connection);
        placeholder
            .close()
            .map_err(|(_connection, error)| StorageError::Sqlite(error))
    }
}

async fn allowed_backup_destination(destination: &Path) -> Result<PathBuf> {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    Ok(assert_allowed_path(
        path_text(destination)?,
        &PathPolicyOptions::new([parent]).allow_missing(),
    )
    .await?)
}

fn remove_sidecars(database_path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = suffixed_path(database_path, suffix);
        for attempt in 1..=5 {
            match remove_file_if_exists(&sidecar) {
                Ok(()) => break,
                Err(_) if attempt < 5 => {
                    std::thread::sleep(Duration::from_millis(25 * attempt));
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or(StorageError::InvalidInput("Path is not valid UTF-8."))
}
