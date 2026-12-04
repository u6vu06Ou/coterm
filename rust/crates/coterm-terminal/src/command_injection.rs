//! Private, self-removing scripts for backend-built shell commands.
//!
//! Only the short source/call line crosses the interactive line editor. The
//! command itself may contain newlines, quotes, secrets, and arbitrary Unicode.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use crate::{PtyError, ShellKind};

const SCRIPT_DIR: &str = "command-injection";
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

pub(crate) struct PreparedCommandInjection {
    pub(crate) typed_line: String,
    pub(crate) script_path: PathBuf,
}

pub(crate) fn prepare_command_injection(
    user_data_path: &Path,
    shell: ShellKind,
    command: &str,
) -> Result<PreparedCommandInjection, PtyError> {
    let directory = user_data_path.join(SCRIPT_DIR);
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    sweep_stale_scripts(&directory);

    let extension = match shell {
        ShellKind::PowerShell5 | ShellKind::Pwsh7 => "ps1",
        ShellKind::Cmd => "cmd",
        _ => "sh",
    };
    let script_path = directory.join(format!("launch-{}.{extension}", Uuid::new_v4()));
    let (typed_line, contents) = script_text(shell, &script_path, command)?;
    let mut file = create_private_file(&script_path)?;
    if let Err(error) = file.write_all(&contents) {
        drop(file);
        let _ = std::fs::remove_file(&script_path);
        return Err(PtyError::Io(error));
    }
    Ok(PreparedCommandInjection {
        typed_line,
        script_path,
    })
}

fn script_text(
    shell: ShellKind,
    path: &Path,
    command: &str,
) -> Result<(String, Vec<u8>), PtyError> {
    let path = path.to_str().ok_or_else(|| {
        PtyError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Command injection path is not valid Unicode.",
        ))
    })?;
    let command = command.strip_suffix('\r').unwrap_or(command);
    match shell {
        ShellKind::PowerShell5 | ShellKind::Pwsh7 => {
            let quoted = powershell_quote(path);
            let typed = format!(". ([ScriptBlock]::Create([IO.File]::ReadAllText({quoted})))\r");
            // ScriptBlock::Create is intentional: the pwsh process does not set
            // ExecutionPolicy Bypass, and in-memory dot-sourcing is not subject
            // to Restricted script-file policy. ReadAllText finishes before the
            // self-delete runs, so secrets do not remain for the agent's life.
            let mut contents = vec![0xef, 0xbb, 0xbf];
            contents.extend_from_slice(
                format!(
                    "Remove-Item -LiteralPath {quoted} -Force -ErrorAction SilentlyContinue\n{command}"
                )
                .as_bytes(),
            );
            Ok((typed, contents))
        }
        ShellKind::Cmd => {
            let typed = format!("call \"{path}\"\r");
            // cmd re-reads a batch file line by line while running it, so a
            // self-delete on its own first line would stop every later line.
            // Keep delete and command on one line: cmd parses the whole line
            // before executing it. cmd commands are single-line by nature.
            let command = command.replace("\r\n", " & ").replace('\n', " & ");
            let contents = format!("@del /q \"{path}\" >nul 2>&1 & {command}\r\n").into_bytes();
            Ok((typed, contents))
        }
        ShellKind::Wsl if cfg!(windows) => {
            let quoted = posix_quote(path);
            let typed = format!(". \"$(wslpath -a {quoted})\"\r");
            let contents = format!("rm -f -- \"${{BASH_SOURCE[0]:-$0}}\"\n{command}").into_bytes();
            Ok((typed, contents))
        }
        _ => {
            let quoted = posix_quote(path);
            let typed = format!(". {quoted}\r");
            let contents = format!("rm -f -- {quoted}\n{command}").into_bytes();
            Ok((typed, contents))
        }
    }
}

fn create_private_file(path: &Path) -> Result<File, PtyError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn sweep_stale_scripts(directory: &Path) {
    let now = SystemTime::now();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("launch-")
            && (name.ends_with(".ps1") || name.ends_with(".sh") || name.ends_with(".cmd")))
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_AFTER);
        if stale && let Err(error) = std::fs::remove_file(entry.path()) {
            tracing::warn!(
                target = "coterm::terminal",
                file = %name,
                %error,
                "Could not remove a stale command injection script"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn assert_private(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }

    #[test]
    fn cmd_script_deletes_itself_on_the_same_line_as_the_command() {
        let path = Path::new(r"C:\Users\me\coterm\command-injection\launch-1.cmd");
        let (typed, contents) = script_text(ShellKind::Cmd, path, "echo one\necho two\r").unwrap();
        assert_eq!(typed, format!("call \"{}\"\r", path.display()));
        let contents = String::from_utf8(contents).unwrap();
        // A self-delete on its own line would stop cmd from reading the rest.
        assert_eq!(contents.lines().count(), 1, "{contents:?}");
        assert_eq!(
            contents,
            format!(
                "@del /q \"{}\" >nul 2>&1 & echo one & echo two\r\n",
                path.display()
            )
        );
    }

    #[test]
    fn powershell_script_is_bom_exact_and_types_only_a_short_line() {
        let root = TempDir::new().unwrap();
        let root = root.path().join("private's 中文");
        let command =
            "$env:ANTHROPIC_AUTH_TOKEN='do-not-echo'\nclaude -p '\"<TAG>$var ` %PATH% 中文'";
        let prepared = prepare_command_injection(&root, ShellKind::Pwsh7, command).unwrap();
        let path = prepared.script_path.to_str().unwrap();
        let quoted = powershell_quote(path);
        let mut expected = vec![0xef, 0xbb, 0xbf];
        expected.extend_from_slice(
            format!(
                "Remove-Item -LiteralPath {quoted} -Force -ErrorAction SilentlyContinue\n{command}"
            )
            .as_bytes(),
        );
        assert_eq!(std::fs::read(&prepared.script_path).unwrap(), expected);
        assert_eq!(
            prepared.typed_line,
            format!(". ([ScriptBlock]::Create([IO.File]::ReadAllText({quoted})))\r")
        );
        assert!(!prepared.typed_line.contains("ANTHROPIC_AUTH_TOKEN"));
        assert!(!prepared.typed_line.contains("do-not-echo"));
        assert_eq!(prepared.typed_line.matches('\n').count(), 0);
        assert!(path.contains("launch-") && path.ends_with(".ps1"));
        #[cfg(unix)]
        {
            assert_private(prepared.script_path.parent().unwrap(), 0o700);
            assert_private(&prepared.script_path, 0o600);
        }
    }

    #[test]
    fn posix_script_is_lf_exact_and_quotes_apostrophes() {
        let root = TempDir::new().unwrap();
        let root = root.path().join("private's 中文");
        let command = "export TOKEN='do-not-echo'\nclaude -p '\"<TAG>$var ` %PATH% 中文'";
        let prepared = prepare_command_injection(&root, ShellKind::Bash, command).unwrap();
        let path = prepared.script_path.to_str().unwrap();
        let quoted = posix_quote(path);
        assert_eq!(
            std::fs::read(&prepared.script_path).unwrap(),
            format!("rm -f -- {quoted}\n{command}").as_bytes()
        );
        assert_eq!(prepared.typed_line, format!(". {quoted}\r"));
        assert!(!prepared.typed_line.contains("do-not-echo"));
        assert!(!prepared.typed_line.contains("claude"));
        assert!(
            !std::fs::read(&prepared.script_path)
                .unwrap()
                .starts_with(&[0xef, 0xbb, 0xbf])
        );
        #[cfg(unix)]
        {
            assert_private(prepared.script_path.parent().unwrap(), 0o700);
            assert_private(&prepared.script_path, 0o600);
        }
    }

    #[test]
    fn injection_creation_sweeps_only_stale_launch_scripts() {
        let root = TempDir::new().unwrap();
        let directory = root.path().join(SCRIPT_DIR);
        std::fs::create_dir_all(&directory).unwrap();
        for name in ["launch-stale.ps1", "launch-stale.sh", "launch-stale.cmd"] {
            let file = File::create(directory.join(name)).unwrap();
            file.set_modified(SystemTime::now() - STALE_AFTER - Duration::from_secs(1))
                .unwrap();
        }
        File::create(directory.join("launch-fresh.ps1")).unwrap();
        File::create(directory.join("launch-stale.txt")).unwrap();
        File::create(directory.join("other.ps1")).unwrap();
        let prepared = prepare_command_injection(root.path(), ShellKind::Bash, "true").unwrap();
        for name in ["launch-stale.ps1", "launch-stale.sh", "launch-stale.cmd"] {
            assert!(!directory.join(name).exists());
        }
        for name in ["launch-fresh.ps1", "launch-stale.txt", "other.ps1"] {
            assert!(directory.join(name).exists());
        }
        assert!(prepared.script_path.exists());
    }
}
