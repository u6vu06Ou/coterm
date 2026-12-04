use std::{collections::BTreeMap, path::Path};

use coterm_contracts::dto::ShellProfile;

#[cfg(unix)]
pub(crate) const SHELL_PROFILE: &str = "bash";
#[cfg(windows)]
pub(crate) const SHELL_PROFILE: &str = "pwsh";

#[cfg(unix)]
pub(crate) fn shell_profile() -> ShellProfile {
    ShellProfile::Bash
}

#[cfg(windows)]
pub(crate) fn shell_profile() -> ShellProfile {
    ShellProfile::Pwsh
}

#[cfg(unix)]
pub(crate) fn isolated_pty_environment(home: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("SHELL".to_owned(), "/bin/bash".to_owned()),
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        ("TERM".to_owned(), "dumb".to_owned()),
    ])
}

#[cfg(windows)]
pub(crate) fn isolated_pty_environment(home: &Path) -> BTreeMap<String, String> {
    use std::path::PathBuf;

    let system_root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("windir"))
        .expect("Windows PTY tests require SystemRoot or windir");
    let system32 = Path::new(&system_root).join("System32");
    let com_spec = std::env::var("ComSpec")
        .unwrap_or_else(|_| system32.join("cmd.exe").to_string_lossy().into_owned());
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let app_data = home.join("AppData/Roaming");
    let local_app_data = home.join("AppData/Local");
    let temp = home.join("temp");
    for directory in [home, &app_data, &local_app_data, &temp] {
        std::fs::create_dir_all(directory).expect("isolated Windows home directory");
    }

    let powershell = system32.join("WindowsPowerShell/v1.0");
    let mut path_entries = vec![system32, PathBuf::from(&system_root), powershell];
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let pwsh_directories = std::env::var_os("ProgramFiles")
        .into_iter()
        .map(PathBuf::from)
        .map(|program_files| program_files.join("PowerShell/7"))
        .chain(std::env::split_paths(&inherited_path));
    for directory in pwsh_directories {
        if directory.join("pwsh.exe").is_file()
            && !path_entries.iter().any(|entry| {
                entry
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&directory.to_string_lossy())
            })
        {
            path_entries.push(directory);
        }
    }
    let path = std::env::join_paths(path_entries)
        .expect("Windows PTY PATH")
        .to_string_lossy()
        .into_owned();
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut environment = BTreeMap::from([
        ("SystemRoot".to_owned(), system_root.clone()),
        ("windir".to_owned(), system_root),
        ("ComSpec".to_owned(), com_spec),
        ("PATHEXT".to_owned(), pathext),
        ("PATH".to_owned(), path),
        ("HOME".to_owned(), text(home)),
        ("USERPROFILE".to_owned(), text(home)),
        ("APPDATA".to_owned(), text(&app_data)),
        ("LOCALAPPDATA".to_owned(), text(&local_app_data)),
        ("TEMP".to_owned(), text(&temp)),
        ("TMP".to_owned(), text(&temp)),
        ("TERM".to_owned(), "dumb".to_owned()),
    ]);
    if let Ok(program_files) = std::env::var("ProgramFiles") {
        environment.insert("ProgramFiles".to_owned(), program_files);
    }
    environment
}

pub(crate) fn prepend_path(environment: &mut BTreeMap<String, String>, directory: &Path) {
    let inherited = std::ffi::OsString::from(
        environment
            .get("PATH")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    let path = std::env::join_paths(
        std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&inherited)),
    )
    .expect("PTY test PATH prefix")
    .to_string_lossy()
    .into_owned();
    environment.insert("PATH".to_owned(), path);
}

#[cfg(unix)]
pub(crate) fn print_line(text: &str) -> String {
    format!("printf '%s\\n' '{}'\r", text.replace('\'', "'\\''"))
}

#[cfg(windows)]
pub(crate) fn print_line(text: &str) -> String {
    format!("Write-Output '{}'\r", text.replace('\'', "''"))
}

#[cfg(unix)]
pub(crate) fn print_line_in_directory(directory: &Path, text: &str) -> String {
    format!(
        "cd '{}'; {}",
        directory.to_string_lossy().replace('\'', "'\\''"),
        print_line(text)
    )
}

#[cfg(windows)]
pub(crate) fn print_line_in_directory(directory: &Path, text: &str) -> String {
    format!(
        "Set-Location -LiteralPath '{}'; {}",
        directory.to_string_lossy().replace('\'', "''"),
        print_line(text)
    )
}
