use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;

use crate::error::RemoteError;

#[cfg(windows)]
const SERVICE_NAME: &str = "coterm-remote";

/// Per-machine token storage. Windows uses Credential Manager through the
/// keyring crate's native backend. Other supported desktops intentionally use
/// owner-only files for M1 rather than adding dbus/Secret Service build deps.
#[derive(Clone, Debug)]
pub struct SecretStore {
    #[cfg(not(windows))]
    root: PathBuf,
}

impl SecretStore {
    pub fn new(user_data_dir: impl AsRef<Path>) -> Self {
        #[cfg(windows)]
        let _ = &user_data_dir;
        Self {
            #[cfg(not(windows))]
            root: user_data_dir.as_ref().join("remote-secrets"),
        }
    }

    pub fn get(&self, machine_id: &str) -> Result<Option<String>, RemoteError> {
        validate_machine_id(machine_id)?;
        self.get_inner(machine_id)
    }

    pub fn set(&self, machine_id: &str, token: &str) -> Result<(), RemoteError> {
        validate_machine_id(machine_id)?;
        if token.is_empty() {
            return Err(RemoteError::InvalidInput(
                "The pairing token must not be empty.".to_owned(),
            ));
        }
        self.set_inner(machine_id, token)
    }

    pub fn delete(&self, machine_id: &str) -> Result<(), RemoteError> {
        validate_machine_id(machine_id)?;
        self.delete_inner(machine_id)
    }

    #[cfg(windows)]
    fn get_inner(&self, machine_id: &str) -> Result<Option<String>, RemoteError> {
        match self.entry(machine_id)?.get_password() {
            Ok(token) => Ok(Some(token)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(RemoteError::SecretStore(error.to_string())),
        }
    }

    #[cfg(windows)]
    fn set_inner(&self, machine_id: &str, token: &str) -> Result<(), RemoteError> {
        self.entry(machine_id)?
            .set_password(token)
            .map_err(|error| RemoteError::SecretStore(error.to_string()))
    }

    #[cfg(windows)]
    fn delete_inner(&self, machine_id: &str) -> Result<(), RemoteError> {
        match self.entry(machine_id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(RemoteError::SecretStore(error.to_string())),
        }
    }

    #[cfg(windows)]
    fn entry(&self, machine_id: &str) -> Result<keyring::Entry, RemoteError> {
        keyring::Entry::new(SERVICE_NAME, machine_id)
            .map_err(|error| RemoteError::SecretStore(error.to_string()))
    }

    #[cfg(not(windows))]
    fn token_path(&self, machine_id: &str) -> PathBuf {
        self.root.join(format!("{machine_id}.token"))
    }

    #[cfg(not(windows))]
    fn get_inner(&self, machine_id: &str) -> Result<Option<String>, RemoteError> {
        match std::fs::read_to_string(self.token_path(machine_id)) {
            Ok(token) => Ok(Some(token)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(not(windows))]
    fn set_inner(&self, machine_id: &str, token: &str) -> Result<(), RemoteError> {
        std::fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = self.token_path(machine_id);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        use std::io::Write;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Also repairs permissions when replacing a pre-existing file.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn delete_inner(&self, machine_id: &str) -> Result<(), RemoteError> {
        match std::fs::remove_file(self.token_path(machine_id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn validate_machine_id(machine_id: &str) -> Result<(), RemoteError> {
    if machine_id.is_empty()
        || machine_id.len() > 128
        || !machine_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(RemoteError::InvalidInput(
            "The remote machine id is invalid.".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn token_files_are_owner_only_and_never_share_the_machine_json() {
        let directory = tempfile::tempdir().unwrap();
        let store = SecretStore::new(directory.path());
        assert_eq!(store.get("machine-1").unwrap(), None);
        store.set("machine-1", "secret-token").unwrap();
        assert_eq!(
            store.get("machine-1").unwrap().as_deref(),
            Some("secret-token")
        );
        let path = directory.path().join("remote-secrets/machine-1.token");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        store.delete("machine-1").unwrap();
        assert_eq!(store.get("machine-1").unwrap(), None);
    }

    #[test]
    fn rejects_path_traversal_machine_ids() {
        let directory = tempfile::tempdir().unwrap();
        let store = SecretStore::new(directory.path());
        assert!(store.get("../outside").is_err());
        assert!(store.set("", "secret").is_err());
    }
}
