//! Stable-channel first-run copy from the pre-Coterm Electron userData dir.
//!
//! The canonical ledger still has one owner: this synchronous preflight runs in
//! the composition root before `Repository::open`. Only the staged destination
//! copy is modified (to rotate the Agent API token); the Electron files are
//! read-only inputs and are never migrated or checkpointed.

use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};
use coterm_storage::{backup_read_only, reset_imported_agent_token};
use serde_json::json;

const LEDGER_FILE: &str = "ai-terminal.sqlite";
pub const IMPORT_MARKER_FILE: &str = "imported-from-electron.json";
const USER_STATE_FILES: [&str; 5] = [
    "attention-inbox.json",
    "dock-layout.json",
    "session-restore.json",
    "ui-zoom.json",
    "glass.flag",
];
// Deliberately excluded: logs/caches/Electron locks; agent-api-token.txt (the
// staged ledger token is also reset); agent-launchers (regenerated from the
// active profile table); and session-index.db, whose TS v2 FTS schema differs
// from Rust's disposable v3 `session-index.sqlite` and is rebuilt from source.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyImportStatus {
    Imported,
    NotNeeded,
    Skipped,
    Failed,
}

#[derive(Debug)]
pub struct LegacyImportOutcome {
    pub status: LegacyImportStatus,
    detail: Option<String>,
}

impl LegacyImportOutcome {
    fn new(status: LegacyImportStatus) -> Self {
        Self {
            status,
            detail: None,
        }
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

/// Run only for the real stable directory. Test overrides and Beta never import.
pub fn import_before_ledger(
    rust_data_dir: &Path,
    legacy_data_dir: &Path,
    stable_channel: bool,
    test_data_override: bool,
    skip_requested: bool,
) -> LegacyImportOutcome {
    if !stable_channel || test_data_override {
        return LegacyImportOutcome::new(LegacyImportStatus::NotNeeded);
    }
    if skip_requested {
        return LegacyImportOutcome::new(LegacyImportStatus::Skipped);
    }
    if rust_data_dir.join(LEDGER_FILE).exists()
        || rust_data_dir.join(IMPORT_MARKER_FILE).exists()
        || !legacy_data_dir.join(LEDGER_FILE).exists()
    {
        return LegacyImportOutcome::new(LegacyImportStatus::NotNeeded);
    }

    match perform_import(rust_data_dir, legacy_data_dir) {
        Ok(()) => LegacyImportOutcome::new(LegacyImportStatus::Imported),
        Err(detail) => LegacyImportOutcome {
            status: LegacyImportStatus::Failed,
            detail: Some(detail),
        },
    }
}

fn perform_import(rust_data_dir: &Path, legacy_data_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(rust_data_dir).map_err(|error| error.to_string())?;
    let staged_ledger = staging_path(rust_data_dir, LEDGER_FILE);
    remove_stale(&staged_ledger)?;

    // All paths are local, fixed application-owned locations rather than
    // renderer input. Refuse an unexpected source symlink before opening it.
    let legacy_ledger = legacy_data_dir.join(LEDGER_FILE);
    reject_symlink(&legacy_ledger)?;
    let counts =
        backup_read_only(&legacy_ledger, &staged_ledger).map_err(|error| error.to_string())?;
    let result = (|| {
        reset_imported_agent_token(&staged_ledger).map_err(|error| error.to_string())?;

        let mut staged_files = Vec::new();
        for name in USER_STATE_FILES {
            let source = legacy_data_dir.join(name);
            if !source.exists() || rust_data_dir.join(name).exists() {
                continue;
            }
            reject_symlink(&source)?;
            if !fs::metadata(&source)
                .map_err(|error| error.to_string())?
                .is_file()
            {
                return Err("Legacy user-state entry is not a regular file.".to_owned());
            }
            let staged = staging_path(rust_data_dir, name);
            remove_stale(&staged)?;
            fs::copy(&source, &staged).map_err(|error| error.to_string())?;
            staged_files.push((name, staged));
        }

        let files = std::iter::once(LEDGER_FILE)
            .chain(staged_files.iter().map(|(name, _)| *name))
            .collect::<Vec<_>>();
        let marker = json!({
            "version": 1,
            "importedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "sourcePath": legacy_data_dir,
            "files": files,
            "ledgerRowCounts": counts,
        });
        let staged_marker = staging_path(rust_data_dir, IMPORT_MARKER_FILE);
        remove_stale(&staged_marker)?;
        fs::write(
            &staged_marker,
            serde_json::to_vec_pretty(&marker).map_err(|e| e.to_string())?,
        )
        .map_err(|error| error.to_string())?;

        let mut installed = Vec::new();
        let commit = (|| {
            install(
                &staged_ledger,
                &rust_data_dir.join(LEDGER_FILE),
                &mut installed,
            )?;
            for (name, staged) in &staged_files {
                install(staged, &rust_data_dir.join(name), &mut installed)?;
            }
            install(
                &staged_marker,
                &rust_data_dir.join(IMPORT_MARKER_FILE),
                &mut installed,
            )?;
            Ok(())
        })();
        if let Err(error) = commit {
            for path in installed.iter().rev() {
                let _ = fs::remove_file(path);
            }
            return Err(error);
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&staged_ledger);
        for name in USER_STATE_FILES
            .into_iter()
            .chain(std::iter::once(IMPORT_MARKER_FILE))
        {
            let _ = fs::remove_file(staging_path(rust_data_dir, name));
        }
    }
    result
}

fn staging_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!(".{name}.legacy-import.tmp"))
}

fn remove_stale(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path).map_err(|error| error.to_string())
        }
        Ok(_) => fs::remove_file(path).map_err(|error| error.to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() {
        return Err("Legacy import does not follow source symlinks.".to_owned());
    }
    Ok(())
}

fn install(staged: &Path, destination: &Path, installed: &mut Vec<PathBuf>) -> Result<(), String> {
    if destination.exists() {
        return Err("Legacy import destination appeared during startup.".to_owned());
    }
    fs::rename(staged, destination).map_err(|error| error.to_string())?;
    installed.push(destination.to_path_buf());
    Ok(())
}

pub const IMPORT_FAILURE_NOTICE: &str = "Coterm could not copy the old Electron data. Your old data was not changed; Coterm will start with an empty workspace.";

#[derive(Debug)]
pub struct PortGuardError {
    port: u16,
    source: io::Error,
}

impl PortGuardError {
    pub fn is_held(&self) -> bool {
        self.source.kind() == io::ErrorKind::AddrInUse
    }

    pub fn message(&self) -> String {
        stable_port_message(self.port)
    }

    pub fn source(&self) -> &io::Error {
        &self.source
    }
}

pub fn stable_port_message(port: u16) -> String {
    format!(
        "Coterm (Electron) seems to be running on port {port} — close it first, then start Coterm again"
    )
}

pub fn check_stable_web_port() -> Result<(), PortGuardError> {
    check_web_port_at(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        coterm_web::config::DEFAULT_WEB_PORT,
    )
}

fn check_web_port_at(address: IpAddr, port: u16) -> Result<(), PortGuardError> {
    match TcpListener::bind((address, port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(source) => Err(PortGuardError { port, source }),
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join("Coterm");
        let rust = temp.path().join("Coterm");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&rust).unwrap();
        let path = legacy.join(LEDGER_FILE);
        let ts_fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/storage/ts-v17.sqlite");
        fs::copy(ts_fixture, &path).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode = WAL;")
            .unwrap();
        for id in ["checkpointed", "wal-only"] {
            connection
                .execute(
                    "INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at)
                     VALUES (?1, ?1, '/workspace', 0, 0, 'now', 'now')",
                    [id],
                )
                .unwrap();
        }
        connection
            .execute_batch(
                "UPDATE settings SET value_json = json_set(
                   value_json, '$.agentApi.enabled', json('true'),
                   '$.agentApi.token', 'electron-secret', '$.theme', 'dark'
                 ) WHERE key = 'app';",
            )
            .unwrap();
        (temp, legacy, rust, connection)
    }

    fn fingerprints(ledger: &Path) -> Vec<(String, Option<Vec<u8>>, SystemTime)> {
        ["", "-wal", "-shm"]
            .into_iter()
            .map(|suffix| {
                let path = sidecar(ledger, suffix);
                let bytes = fs::read(&path).unwrap();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                // -shm is shared memory, not ledger content: a same-process
                // writer lets read-only SQLite update its transient read marks.
                let digest = (suffix != "-shm").then(|| Sha256::digest(bytes).to_vec());
                (suffix.to_owned(), digest, modified)
            })
            .collect()
    }

    fn sidecar(path: &Path, suffix: &str) -> PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    #[test]
    fn first_run_copies_ts_wal_rows_and_safe_state_without_touching_legacy() {
        let (_temp, legacy, rust, legacy_connection) = fixture();
        for name in USER_STATE_FILES {
            fs::write(
                legacy.join(name),
                if name == "glass.flag" { "" } else { "{}" },
            )
            .unwrap();
        }
        fs::write(legacy.join("agent-api-token.txt"), "electron-secret").unwrap();
        fs::write(legacy.join("session-index.db"), "disposable").unwrap();
        fs::create_dir(legacy.join("agent-launchers")).unwrap();
        fs::write(legacy.join("agent-launchers/claude.ps1"), "old path").unwrap();
        fs::create_dir(legacy.join("logs")).unwrap();
        fs::write(legacy.join("logs/app.log"), "private").unwrap();

        let before = fingerprints(&legacy.join(LEDGER_FILE));
        let outcome = import_before_ledger(&rust, &legacy, true, false, false);
        assert_eq!(outcome.status, LegacyImportStatus::Imported);
        assert_eq!(fingerprints(&legacy.join(LEDGER_FILE)), before);

        // Repository opens the TS-era copy in place; migrations do not need to
        // touch the source. WAL-only project and non-token settings survive.
        let repository = coterm_storage::Repository::open(rust.join(LEDGER_FILE)).unwrap();
        assert_eq!(repository.list_projects().unwrap().len(), 3);
        drop(repository);

        let imported = Connection::open(rust.join(LEDGER_FILE)).unwrap();
        let raw_settings: String = imported
            .query_row(
                "SELECT value_json FROM settings WHERE key = 'app'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let settings: Value = serde_json::from_str(&raw_settings).unwrap();
        assert_eq!(settings["agentApi"]["enabled"], true);
        assert_eq!(settings["agentApi"]["token"], "");
        assert_eq!(settings["theme"], "dark");
        let wal_only: String = imported
            .query_row(
                "SELECT name FROM projects WHERE id = 'wal-only'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(wal_only, "wal-only");
        drop(imported);

        for name in USER_STATE_FILES {
            assert!(rust.join(name).is_file(), "missing {name}");
        }
        for name in [
            "agent-api-token.txt",
            "session-index.db",
            "agent-launchers",
            "logs",
        ] {
            assert!(!rust.join(name).exists(), "must not import {name}");
        }

        let marker: Value =
            serde_json::from_slice(&fs::read(rust.join(IMPORT_MARKER_FILE)).unwrap()).unwrap();
        assert_eq!(marker["sourcePath"], json!(legacy));
        assert_eq!(marker["ledgerRowCounts"]["projects"], 3);
        assert_eq!(marker["ledgerRowCounts"]["settings"], 1);
        assert_eq!(marker["files"].as_array().unwrap().len(), 6);

        let marker_before = fs::read(rust.join(IMPORT_MARKER_FILE)).unwrap();
        let second = import_before_ledger(&rust, &legacy, true, false, false);
        assert_eq!(second.status, LegacyImportStatus::NotNeeded);
        assert_eq!(
            fs::read(rust.join(IMPORT_MARKER_FILE)).unwrap(),
            marker_before
        );
        drop(legacy_connection);
    }

    #[test]
    fn marker_skip_beta_test_override_and_existing_ledger_never_import() {
        let (_temp, legacy, rust, _connection) = fixture();
        fs::create_dir_all(&rust).unwrap();
        fs::write(rust.join(IMPORT_MARKER_FILE), "done").unwrap();
        assert_eq!(
            import_before_ledger(&rust, &legacy, true, false, false).status,
            LegacyImportStatus::NotNeeded
        );
        assert!(!rust.join(LEDGER_FILE).exists());
        assert_eq!(
            import_before_ledger(&rust, &legacy, true, false, true).status,
            LegacyImportStatus::Skipped
        );
        assert_eq!(
            import_before_ledger(&rust, &legacy, false, false, false).status,
            LegacyImportStatus::NotNeeded
        );
        assert_eq!(
            import_before_ledger(&rust, &legacy, true, true, false).status,
            LegacyImportStatus::NotNeeded
        );
        fs::remove_file(rust.join(IMPORT_MARKER_FILE)).unwrap();
        fs::write(rust.join(LEDGER_FILE), "existing").unwrap();
        assert_eq!(
            import_before_ledger(&rust, &legacy, true, false, false).status,
            LegacyImportStatus::NotNeeded
        );
        assert_eq!(fs::read(rust.join(LEDGER_FILE)).unwrap(), b"existing");
    }

    #[test]
    fn failure_during_state_copy_rolls_back_every_partial_file() {
        let (_temp, legacy, rust, _connection) = fixture();
        fs::create_dir(legacy.join("attention-inbox.json")).unwrap();
        fs::write(legacy.join("dock-layout.json"), "{}").unwrap();
        fs::write(rust.join("ui-zoom.json"), "existing").unwrap();

        let outcome = import_before_ledger(&rust, &legacy, true, false, false);
        assert_eq!(outcome.status, LegacyImportStatus::Failed);
        assert!(outcome.detail().is_some());
        assert!(!rust.join(LEDGER_FILE).exists());
        assert!(!rust.join(IMPORT_MARKER_FILE).exists());
        assert!(!rust.join("dock-layout.json").exists());
        assert_eq!(fs::read(rust.join("ui-zoom.json")).unwrap(), b"existing");
        assert_eq!(
            fs::read_dir(&rust)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            ["ui-zoom.json"]
        );
    }

    #[test]
    fn held_stable_port_has_clear_error_without_opening_ledger() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = check_web_port_at(IpAddr::V4(Ipv4Addr::LOCALHOST), port).unwrap_err();
        assert!(error.is_held());
        assert_eq!(error.message(), stable_port_message(port));
        assert!(error.message().contains("close it first"));
        let temp = tempfile::tempdir().unwrap();
        assert!(!temp.path().join(LEDGER_FILE).exists());
        drop(listener);
        check_web_port_at(IpAddr::V4(Ipv4Addr::LOCALHOST), port).unwrap();
    }
}
