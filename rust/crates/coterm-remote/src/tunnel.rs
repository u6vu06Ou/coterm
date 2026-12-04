use std::{
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use coterm_security::NoConsoleWindow;
use coterm_security::redact_egress;
use tokio::io::AsyncReadExt;

use crate::error::RemoteError;

pub use crate::ssh::SSH_EXECUTABLE_ENV;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_STDERR_LINES: usize = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelOptions {
    pub ssh_executable: PathBuf,
}

impl Default for TunnelOptions {
    fn default() -> Self {
        Self {
            ssh_executable: std::env::var_os(SSH_EXECUTABLE_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(default_ssh_executable),
        }
    }
}

fn default_ssh_executable() -> PathBuf {
    crate::ssh::system_ssh_executable()
}

pub fn validate_ssh_alias(alias: &str) -> Result<(), RemoteError> {
    if !crate::ssh::is_valid_ssh_alias(alias) {
        return Err(RemoteError::InvalidInput(
            "sshAlias must be non-empty and contain no leading dash, whitespace, or control characters."
                .to_owned(),
        ));
    }
    Ok(())
}

/// Exact argv shared by production and the fake-ssh integration tests. No shell
/// is involved, so aliases cannot add OpenSSH options or commands.
pub fn ssh_arguments(
    ssh_alias: &str,
    local_port: u16,
    remote_port: u16,
) -> Result<Vec<String>, RemoteError> {
    validate_ssh_alias(ssh_alias)?;
    if local_port == 0 {
        return Err(RemoteError::InvalidInput(
            "The local tunnel port must be non-zero.".to_owned(),
        ));
    }
    if remote_port == 0 {
        return Err(RemoteError::InvalidInput(
            "The remote daemon port must be non-zero.".to_owned(),
        ));
    }
    Ok(vec![
        "-N".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-L".to_owned(),
        format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}"),
        ssh_alias.to_owned(),
    ])
}

pub(crate) fn spawn_ssh(
    options: &TunnelOptions,
    ssh_alias: &str,
    local_port: u16,
    remote_port: u16,
) -> Result<tokio::process::Child, RemoteError> {
    let arguments = ssh_arguments(ssh_alias, local_port, remote_port)?;
    let mut command = Command::new(&options.ssh_executable).no_console_window();
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command);
    child.kill_on_drop(true);
    Ok(child.spawn()?)
}

fn is_forwarded_connection_refusal(line: &str) -> bool {
    const MESSAGE: &str = ": open failed: connect failed: Connection refused";
    line.strip_prefix("channel ")
        .and_then(|rest| rest.strip_suffix(MESSAGE))
        .is_some_and(|channel| {
            !channel.is_empty() && channel.chars().all(|character| character.is_ascii_digit())
        })
}

fn format_ssh_stderr_tail(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    // Every health probe can emit this per-channel diagnostic while the remote
    // daemon port is refusing connections. Keep one actionable example and all
    // other SSH diagnostics; PTY output never travels through this stderr pipe.
    let mut saw_forwarded_refusal = false;
    let lines = text
        .lines()
        .filter(|line| {
            if !is_forwarded_connection_refusal(line) {
                return true;
            }
            if saw_forwarded_refusal {
                return false;
            }
            saw_forwarded_refusal = true;
            true
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return None;
    }
    Some(redact_egress(
        &lines[lines.len().saturating_sub(MAX_STDERR_LINES)..].join("\n"),
    ))
}

pub(crate) async fn read_stderr_tail(mut stderr: tokio::process::ChildStderr) -> Option<String> {
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 2048];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                bytes.extend_from_slice(&chunk[..read]);
                if bytes.len() > MAX_STDERR_BYTES {
                    let excess = bytes.len() - MAX_STDERR_BYTES;
                    bytes.drain(..excess);
                }
            }
            Err(_) => return None,
        }
    }
    format_ssh_stderr_tail(&bytes)
}

/// First failure waits one second, then doubles to a thirty-second cap.
pub fn reconnect_delay(consecutive_failures: u32) -> Duration {
    crate::ssh::reconnect_delay(consecutive_failures)
}

pub fn free_loopback_port() -> Result<u16, RemoteError> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructs_exact_ssh_argv_without_a_shell() {
        assert_eq!(
            ssh_arguments("builder@example", 45_123, 18_420).unwrap(),
            [
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "BatchMode=yes",
                "-L",
                "127.0.0.1:45123:127.0.0.1:18420",
                "builder@example",
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repeated_forward_refusals_do_not_hide_other_ssh_errors() {
        let mut child = tokio::process::Command::new("/bin/sh");
        child
            .arg("-c")
            .arg(
                "printf 'Permission denied (publickey).\\n' >&2; \
                 i=1; while [ \"$i\" -le 20 ]; do \
                   printf 'channel %s: open failed: connect failed: Connection refused\\n' \"$i\" >&2; \
                   i=$((i + 1)); \
                 done",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = child.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let output = read_stderr_tail(stderr).await.unwrap();
        child.wait().await.unwrap();

        assert_eq!(
            output,
            "Permission denied (publickey).\n\
             channel 1: open failed: connect failed: Connection refused"
        );
    }

    #[test]
    fn rejects_ssh_option_and_shell_injection() {
        for alias in [
            "",
            "-oProxyCommand=bad",
            "-V",
            "host name",
            "host\nevil",
            "host\0evil",
        ] {
            assert!(validate_ssh_alias(alias).is_err(), "accepted {alias:?}");
        }
        for alias in ["my-server", "user@my-server", "host:22", "jump,work"] {
            assert!(validate_ssh_alias(alias).is_ok(), "rejected {alias:?}");
        }
    }

    #[test]
    fn reconnect_backoff_doubles_from_one_to_thirty_seconds() {
        let schedule = (1..=8)
            .map(|failure| reconnect_delay(failure).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(schedule, [1, 2, 4, 8, 16, 30, 30, 30]);
    }
}
