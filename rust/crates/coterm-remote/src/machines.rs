use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::error::RemoteError;

pub const DEFAULT_REMOTE_PORT: u16 = 18_420;
const PALETTE: [&str; 6] = [
    "#6ea8fe", "#75b798", "#ffda6a", "#e599f7", "#ffa69e", "#66d9e8",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteMachineStatus {
    Connected,
    #[default]
    Connecting,
    Offline,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMachine {
    pub id: String,
    pub name: String,
    pub ssh_alias: String,
    #[serde(default = "default_remote_port")]
    pub remote_port: u16,
    pub color: String,
    #[serde(default)]
    pub status: RemoteMachineStatus,
    #[serde(default)]
    pub last_error: Option<String>,
}

const fn default_remote_port() -> u16 {
    DEFAULT_REMOTE_PORT
}

impl RemoteMachine {
    pub fn new(
        id: String,
        name: String,
        ssh_alias: String,
        remote_port: u16,
        index: usize,
    ) -> Self {
        Self {
            id,
            name,
            ssh_alias,
            remote_port,
            color: PALETTE[index % PALETTE.len()].to_owned(),
            status: RemoteMachineStatus::Offline,
            last_error: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SavedMachine {
    id: String,
    name: String,
    ssh_alias: String,
    #[serde(default = "default_remote_port")]
    remote_port: u16,
    color: String,
}

impl From<RemoteMachine> for SavedMachine {
    fn from(machine: RemoteMachine) -> Self {
        Self {
            id: machine.id,
            name: machine.name,
            ssh_alias: machine.ssh_alias,
            remote_port: machine.remote_port,
            color: machine.color,
        }
    }
}

impl From<SavedMachine> for RemoteMachine {
    fn from(machine: SavedMachine) -> Self {
        Self {
            id: machine.id,
            name: machine.name,
            ssh_alias: machine.ssh_alias,
            remote_port: machine.remote_port,
            color: machine.color,
            status: RemoteMachineStatus::Offline,
            last_error: None,
        }
    }
}

/// Non-secret machine metadata only. A separate disk DTO keeps runtime status
/// out of persistence while including it in the renderer-facing RemoteMachine.
#[derive(Clone, Debug)]
pub struct MachineStore {
    path: PathBuf,
}

impl MachineStore {
    pub fn new(user_data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: user_data_dir.as_ref().join("remote-machines.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Vec<RemoteMachine>, RemoteError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let machines: Vec<SavedMachine> = serde_json::from_slice(&bytes)?;
        Ok(machines.into_iter().map(RemoteMachine::from).collect())
    }

    pub fn save(&self, machines: &[RemoteMachine]) -> Result<(), RemoteError> {
        let parent = self.path.parent().ok_or_else(|| {
            RemoteError::InvalidInput("The machine store path has no parent directory.".to_owned())
        })?;
        fs::create_dir_all(parent)?;
        let temporary = parent.join(format!(
            ".remote-machines.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let result = (|| -> Result<(), RemoteError> {
            let saved = machines
                .iter()
                .cloned()
                .map(SavedMachine::from)
                .collect::<Vec<_>>();
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(&saved)?)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_port_and_round_trips_without_runtime_status_or_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let store = MachineStore::new(directory.path());
        assert!(store.load().unwrap().is_empty());
        let mut machine = RemoteMachine::new(
            "machine-1".to_owned(),
            "Builder".to_owned(),
            "builder".to_owned(),
            DEFAULT_REMOTE_PORT,
            0,
        );
        machine.status = RemoteMachineStatus::Connected;
        machine.last_error = Some("never persist status".to_owned());
        store.save(std::slice::from_ref(&machine)).unwrap();

        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains("never persist status"));
        assert!(!raw.contains("status"));
        assert!(!raw.contains("token"));
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].remote_port, 18_420);
        assert_eq!(loaded[0].status, RemoteMachineStatus::Offline);
        assert_eq!(loaded[0].last_error, None);
        assert!(!store.path().with_extension("tmp").exists());
        let renderer = serde_json::to_value(&machine).unwrap();
        assert_eq!(renderer["status"], "connected");
        assert_eq!(renderer["lastError"], "never persist status");
        assert_eq!(renderer["sshAlias"], "builder");
    }

    #[test]
    fn colors_cycle_through_the_small_palette() {
        let colors = (0..8)
            .map(|index| {
                RemoteMachine::new(
                    index.to_string(),
                    "m".to_owned(),
                    "alias".to_owned(),
                    DEFAULT_REMOTE_PORT,
                    index,
                )
                .color
            })
            .collect::<Vec<_>>();
        assert_eq!(colors[0], colors[6]);
        assert_ne!(colors[0], colors[1]);
    }

    #[test]
    fn legacy_machine_entry_defaults_to_contract_port() {
        let directory = tempfile::tempdir().unwrap();
        let store = MachineStore::new(directory.path());
        fs::write(
            store.path(),
            r##"[{"id":"one","name":"one","sshAlias":"my-server","color":"#fff"}]"##,
        )
        .unwrap();
        assert_eq!(store.load().unwrap()[0].remote_port, DEFAULT_REMOTE_PORT);
    }
}
