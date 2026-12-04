//! SSH behavior shared by the desktop forwarder and the daemon reverse forwarder.

use std::path::PathBuf;
use std::time::Duration;

pub const SSH_EXECUTABLE_ENV: &str = "COTERM_REMOTE_SSH";

#[cfg(windows)]
pub fn system_ssh_executable() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join("System32/OpenSSH/ssh.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("ssh.exe"))
}

#[cfg(not(windows))]
pub fn system_ssh_executable() -> PathBuf {
    PathBuf::from("ssh")
}

pub fn is_valid_ssh_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 512
        && !alias.starts_with('-')
        && !alias.chars().any(char::is_whitespace)
        && !alias.chars().any(char::is_control)
}

/// First failure waits one second, then doubles to a thirty-second cap.
pub fn reconnect_delay(consecutive_failures: u32) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    Duration::from_secs(1_u64 << exponent).min(Duration::from_secs(30))
}
