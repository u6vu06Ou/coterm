use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};

use coterm_security::PathPolicyError;
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::Result;
use crate::migrations;

/// A file-backed SQLite ledger with the same startup settings as the Electron version.
///
/// The synchronous connection is intended to be serialized by the runtime that owns it.
/// Transaction closures receive the active transaction, so nested repository operations
/// can join it without issuing a second `BEGIN`.
pub struct AppDatabase {
    path: PathBuf,
    pub(crate) connection: Connection,
}

impl AppDatabase {
    /// Create the parent directory, open SQLite, configure it, and migrate to v18.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        Self::from_connection(path.to_path_buf(), connection)
    }

    /// Open an isolated transient ledger. SQLite cannot put an in-memory DB in WAL mode.
    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(PathBuf::from(":memory:"), Connection::open_in_memory()?)
    }

    fn from_connection(path: PathBuf, mut connection: Connection) -> Result<Self> {
        // Keep this order aligned with database.ts. journal_mode is persistent;
        // foreign_keys and busy_timeout are connection-local.
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        migrations::migrate(&mut connection)?;
        Ok(Self { path, connection })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    pub fn schema_version(&self) -> Result<i64> {
        migrations::schema_version(&self.connection)
    }

    /// Run an atomic `BEGIN IMMEDIATE` transaction and roll back on any error.
    pub fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = operation(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    /// File-backed SQLite persists each COMMIT; this preserves the old durable marker.
    pub fn persist(&self) {}

    /// Fold the WAL back into the main database file and truncate it, so a
    /// clean quit leaves a self-contained `.sqlite` and a near-empty `-wal`.
    /// Every COMMIT is already durable; this is only the tidy shutdown step.
    pub fn checkpoint_wal(&self) -> Result<()> {
        self.connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn close(self) -> Result<()> {
        self.connection
            .close()
            .map_err(|(_connection, error)| StorageError::Sqlite(error))
    }
}

#[derive(Debug)]
pub enum StorageError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Path(PathPolicyError),
    NotFound(&'static str),
    InvalidInput(&'static str),
}

impl Display for StorageError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "storage I/O failed: {error}"),
            Self::Sqlite(error) => write!(formatter, "SQLite operation failed: {error}"),
            Self::Json(error) => write!(formatter, "stored JSON is invalid: {error}"),
            Self::Path(error) => write!(formatter, "{error}"),
            Self::NotFound(message) | Self::InvalidInput(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::NotFound(_) | Self::InvalidInput(_) => None,
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<PathPolicyError> for StorageError {
    fn from(error: PathPolicyError) -> Self {
        Self::Path(error)
    }
}
