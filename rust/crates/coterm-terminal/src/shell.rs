use std::collections::BTreeMap;
use std::path::Path;
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

use coterm_contracts::dto::ShellProfile;

use crate::PtyError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    PowerShell5,
    Pwsh7,
    Cmd,
    Wsl,
    Zsh,
    Bash,
    Fish,
    Login,
}

impl ShellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerShell5 => "powershell5",
            Self::Pwsh7 => "pwsh7",
            Self::Cmd => "cmd",
            Self::Wsl => "wsl",
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Fish => "fish",
            Self::Login => "login-shell",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellResolution {
    pub profile: ShellProfile,
    pub kind: ShellKind,
    pub executable: String,
    pub args: Vec<String>,
    pub attempted: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellPlatform {
    Windows,
    Unix,
}

pub fn shell_profile_name(profile: ShellProfile) -> &'static str {
    match profile {
        ShellProfile::Powershell => "powershell",
        ShellProfile::Pwsh => "pwsh",
        ShellProfile::Cmd => "cmd",
        ShellProfile::Wsl => "wsl",
        ShellProfile::Zsh => "zsh",
        ShellProfile::Bash => "bash",
    }
}

pub fn shell_title(profile: ShellProfile) -> &'static str {
    match profile {
        ShellProfile::Cmd => "Command Prompt",
        ShellProfile::Wsl => "WSL",
        ShellProfile::Zsh => "Zsh",
        ShellProfile::Bash => "Bash",
        ShellProfile::Powershell | ShellProfile::Pwsh => "PowerShell",
    }
}

pub fn resolve_shell(
    profile: ShellProfile,
    env: &BTreeMap<String, String>,
) -> Result<ShellResolution, PtyError> {
    let platform = if cfg!(windows) {
        ShellPlatform::Windows
    } else {
        ShellPlatform::Unix
    };
    let passwd_shell = login_shell_from_passwd();
    resolve_shell_for(
        profile,
        env,
        platform,
        &|path| Path::new(path).is_file(),
        passwd_shell,
        &|| query_store_pwsh(env),
    )
}

#[cfg(unix)]
fn login_shell_from_passwd() -> Option<String> {
    use uzers::os::unix::UserExt;

    let user = uzers::get_user_by_uid(uzers::get_current_uid())?;
    let shell = user.shell().to_str()?.trim();
    (!shell.is_empty()).then(|| shell.to_owned())
}

#[cfg(not(unix))]
fn login_shell_from_passwd() -> Option<String> {
    None
}

fn resolve_shell_for(
    profile: ShellProfile,
    env: &BTreeMap<String, String>,
    platform: ShellPlatform,
    exists: &dyn Fn(&str) -> bool,
    passwd_shell: Option<String>,
    query_store_pwsh: &dyn Fn() -> Option<String>,
) -> Result<ShellResolution, PtyError> {
    match platform {
        ShellPlatform::Windows => resolve_windows_shell(profile, env, exists, query_store_pwsh),
        ShellPlatform::Unix => resolve_unix_shell(profile, env, exists, passwd_shell),
    }
}

fn resolve_windows_shell(
    profile: ShellProfile,
    env: &BTreeMap<String, String>,
    exists: &dyn Fn(&str) -> bool,
    query_store_pwsh: &dyn Fn() -> Option<String>,
) -> Result<ShellResolution, PtyError> {
    let mut attempted = Vec::new();
    // RealPTY integration tests compile this library without cfg(test). They
    // can still isolate PowerShell from machine/user profiles that may replace
    // the `claude` command with a function or alias which shadows PATH fakes.
    let disable_pwsh_profile = env.contains_key("COTERM_TEST_DISABLE_PWSH_PROFILE");
    match profile {
        ShellProfile::Powershell => {
            let system_root = env.get("SystemRoot").map_or("C:\\Windows", String::as_str);
            let system_powershell = windows_join(
                system_root,
                "System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            );
            attempted.push(system_powershell.clone());
            if exists(&system_powershell) {
                return Ok(windows_resolution(
                    profile,
                    ShellKind::PowerShell5,
                    system_powershell,
                    attempted,
                    disable_pwsh_profile,
                ));
            }
            let path = find_on_path("powershell.exe", env, ShellPlatform::Windows, exists);
            attempted.extend(path.searched);
            if let Some(executable) = path.found {
                return Ok(windows_resolution(
                    profile,
                    ShellKind::PowerShell5,
                    executable,
                    attempted,
                    disable_pwsh_profile,
                ));
            }
            attempted.push("powershell.exe".to_owned());
            Err(PtyError::ShellUnavailable(format_shell_unavailable(
                profile, &attempted,
            )))
        }
        ShellProfile::Pwsh => {
            if let Some(program_files) = env.get("ProgramFiles") {
                let candidate = windows_join(program_files, "PowerShell\\7\\pwsh.exe");
                attempted.push(candidate.clone());
                if exists(&candidate) {
                    return Ok(windows_resolution(
                        profile,
                        ShellKind::Pwsh7,
                        candidate,
                        attempted,
                        disable_pwsh_profile,
                    ));
                }
            }
            if let Some(store_exe) = query_store_pwsh() {
                attempted.push(store_exe.clone());
                return Ok(windows_resolution(
                    profile,
                    ShellKind::Pwsh7,
                    store_exe,
                    attempted,
                    disable_pwsh_profile,
                ));
            }
            let path = find_on_path("pwsh.exe", env, ShellPlatform::Windows, exists);
            attempted.extend(path.searched);
            if let Some(executable) = path.found {
                return Ok(windows_resolution(
                    profile,
                    ShellKind::Pwsh7,
                    executable,
                    attempted,
                    disable_pwsh_profile,
                ));
            }
            attempted.push("pwsh.exe".to_owned());
            // Microsoft Store app-exec aliases are invisible to ordinary file
            // existence checks but are resolvable by CreateProcess/ConPTY.
            Ok(windows_resolution(
                profile,
                ShellKind::Pwsh7,
                "pwsh.exe".to_owned(),
                attempted,
                disable_pwsh_profile,
            ))
        }
        ShellProfile::Cmd => {
            let executable = env
                .get("ComSpec")
                .cloned()
                .unwrap_or_else(|| "cmd.exe".to_owned());
            Ok(windows_resolution(
                profile,
                ShellKind::Cmd,
                executable.clone(),
                vec![executable],
                disable_pwsh_profile,
            ))
        }
        ShellProfile::Wsl => Ok(windows_resolution(
            profile,
            ShellKind::Wsl,
            "wsl.exe".to_owned(),
            vec!["wsl.exe".to_owned()],
            disable_pwsh_profile,
        )),
        // Keep the historical passthrough for a profile explicitly selected on
        // an unsupported host. The shell picker hides these entries on Linux.
        ShellProfile::Zsh | ShellProfile::Bash => {
            let name = if profile == ShellProfile::Zsh {
                "zsh"
            } else {
                "bash"
            };
            let kind = if profile == ShellProfile::Zsh {
                ShellKind::Zsh
            } else {
                ShellKind::Bash
            };
            Ok(windows_resolution(
                profile,
                kind,
                name.to_owned(),
                vec![name.to_owned()],
                disable_pwsh_profile,
            ))
        }
    }
}

fn resolve_unix_shell(
    profile: ShellProfile,
    env: &BTreeMap<String, String>,
    exists: &dyn Fn(&str) -> bool,
    passwd_shell: Option<String>,
) -> Result<ShellResolution, PtyError> {
    if profile == ShellProfile::Bash {
        let mut attempted = Vec::new();
        for candidate in [env.get("SHELL").cloned(), passwd_shell]
            .into_iter()
            .flatten()
        {
            let candidate = candidate.trim().to_owned();
            if candidate.is_empty() || attempted.contains(&candidate) {
                continue;
            }
            attempted.push(candidate.clone());
            if exists(&candidate) {
                let kind = classify_unix_shell(&candidate);
                return Ok(unix_resolution(profile, kind, candidate, attempted));
            }
        }
        let path = find_on_path("bash", env, ShellPlatform::Unix, exists);
        attempted.extend(path.searched);
        if let Some(executable) = path.found {
            return Ok(unix_resolution(
                profile,
                ShellKind::Bash,
                executable,
                attempted,
            ));
        }
        attempted.push("/bin/bash".to_owned());
        if exists("/bin/bash") {
            return Ok(unix_resolution(
                profile,
                ShellKind::Bash,
                "/bin/bash".to_owned(),
                attempted,
            ));
        }
        return Err(PtyError::ShellUnavailable(format_shell_unavailable(
            profile, &attempted,
        )));
    }

    let (kind, executable) = match profile {
        ShellProfile::Powershell => (ShellKind::PowerShell5, "powershell.exe"),
        ShellProfile::Pwsh => (ShellKind::Pwsh7, "pwsh"),
        ShellProfile::Cmd => (
            ShellKind::Cmd,
            env.get("ComSpec").map_or("cmd.exe", String::as_str),
        ),
        ShellProfile::Wsl => (ShellKind::Wsl, "wsl.exe"),
        ShellProfile::Zsh => (ShellKind::Zsh, "zsh"),
        ShellProfile::Bash => unreachable!("bash is resolved above"),
    };
    Ok(unix_resolution(
        profile,
        kind,
        executable.to_owned(),
        vec![executable.to_owned()],
    ))
}

fn classify_unix_shell(executable: &str) -> ShellKind {
    let name = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(executable)
        .trim_end_matches(".exe")
        .to_ascii_lowercase();
    match name.as_str() {
        "bash" => ShellKind::Bash,
        "zsh" => ShellKind::Zsh,
        "fish" => ShellKind::Fish,
        "pwsh" | "powershell" => ShellKind::Pwsh7,
        _ => ShellKind::Login,
    }
}

struct PathSearch {
    found: Option<String>,
    searched: Vec<String>,
}

fn find_on_path(
    name: &str,
    env: &BTreeMap<String, String>,
    platform: ShellPlatform,
    exists: &dyn Fn(&str) -> bool,
) -> PathSearch {
    let mut searched = Vec::new();
    let path = env.get("PATH").or_else(|| env.get("Path"));
    let delimiter = if platform == ShellPlatform::Windows {
        ';'
    } else {
        ':'
    };
    for directory in path.into_iter().flat_map(|value| value.split(delimiter)) {
        let directory = directory.trim();
        if directory.is_empty() {
            continue;
        }
        let candidate = if platform == ShellPlatform::Windows {
            windows_join(directory, name)
        } else {
            Path::new(directory)
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        searched.push(candidate.clone());
        if exists(&candidate) {
            return PathSearch {
                found: Some(candidate),
                searched,
            };
        }
    }
    PathSearch {
        found: None,
        searched,
    }
}

fn windows_join(base: &str, suffix: &str) -> String {
    let separator = if base.ends_with(['\\', '/']) {
        ""
    } else {
        "\\"
    };
    format!("{base}{separator}{suffix}")
}

fn windows_resolution(
    profile: ShellProfile,
    kind: ShellKind,
    executable: String,
    attempted: Vec<String>,
    disable_pwsh_profile: bool,
) -> ShellResolution {
    let mut args = match profile {
        ShellProfile::Powershell | ShellProfile::Pwsh => vec![
            "-NoLogo".to_owned(),
            "-NoExit".to_owned(),
            "-Command".to_owned(),
            pwsh_bootstrap_command(),
        ],
        ShellProfile::Cmd => vec!["/k".to_owned(), "chcp 65001 > nul".to_owned()],
        ShellProfile::Wsl => Vec::new(),
        ShellProfile::Zsh | ShellProfile::Bash => vec!["-l".to_owned()],
    };
    if disable_pwsh_profile && matches!(profile, ShellProfile::Powershell | ShellProfile::Pwsh) {
        args.insert(1, "-NoProfile".to_owned());
    }
    ShellResolution {
        profile,
        kind,
        executable,
        args,
        attempted,
    }
}

fn unix_resolution(
    profile: ShellProfile,
    kind: ShellKind,
    executable: String,
    attempted: Vec<String>,
) -> ShellResolution {
    let args = match kind {
        ShellKind::Pwsh7 => vec![
            "-NoLogo".to_owned(),
            "-Login".to_owned(),
            "-Interactive".to_owned(),
        ],
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Fish | ShellKind::Login => {
            vec!["-l".to_owned(), "-i".to_owned()]
        }
        ShellKind::Wsl => Vec::new(),
        ShellKind::PowerShell5 | ShellKind::Cmd => Vec::new(),
    };
    ShellResolution {
        profile,
        kind,
        executable,
        args,
        attempted,
    }
}

fn format_shell_unavailable(profile: ShellProfile, attempted: &[String]) -> String {
    let profile_name = shell_profile_name(profile);
    let kind = match profile {
        ShellProfile::Powershell => "Windows PowerShell 5.1",
        ShellProfile::Pwsh => "PowerShell 7 (pwsh)",
        ShellProfile::Cmd => "Command Prompt",
        ShellProfile::Wsl => "WSL",
        ShellProfile::Zsh => "zsh",
        ShellProfile::Bash => "bash",
    };
    format!(
        "Shell unavailable for profile \"{profile_name}\" ({kind}). Tried: {}",
        attempted.join("; ")
    )
}

/// PowerShell integration is injected per process; the user's profile is not
/// modified. The command is kept equivalent to the Electron implementation.
pub fn pwsh_bootstrap_command() -> String {
    [
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8",
        "$OutputEncoding=[Text.Encoding]::UTF8",
        "chcp 65001 > $null",
        "if (Get-Module PSReadLine) { Set-PSReadLineOption -PredictionSource None }",
        "if ((Get-Module PSReadLine) -and $ExecutionContext.SessionState.LanguageMode -eq 'FullLanguage' -and -not (Test-Path variable:global:__CotermShellIntegration)) {",
        "  $Global:__CotermShellIntegration = @{ OriginalPrompt = $function:Prompt; OriginalReadLine = $function:PSConsoleHostReadLine; InExecution = $false }",
        "  function Global:__CotermEscape([string]$value) {",
        "    $builder = [Text.StringBuilder]::new()",
        "    foreach ($character in $value.ToCharArray()) {",
        "      $code = [int]$character",
        "      if ($code -eq 92) { [void]$builder.Append('\\\\') } elseif ($code -le 32 -or $code -eq 59) { [void]$builder.Append(('\\x{0:x2}' -f $code)) } else { [void]$builder.Append($character) }",
        "    }",
        "    return $builder.ToString()",
        "  }",
        "  function Global:Prompt {",
        "    $fakeCode = [int]!$Global:?",
        "    Microsoft.PowerShell.Core\\Set-StrictMode -Off",
        "    $result = ''",
        "    if ($Global:__CotermShellIntegration.InExecution) { $Global:__CotermShellIntegration.InExecution = $false; $result += ([char]27 + ']633;D;' + $fakeCode + [char]7) }",
        "    $result += ([char]27 + ']633;A' + [char]7)",
        "    if ($PWD.Provider.Name -eq 'FileSystem') { $result += ([char]27 + ']633;P;Cwd=' + (__CotermEscape $PWD.ProviderPath) + [char]7) }",
        "    if ($fakeCode -ne 0) { Write-Error 'coterm-status' -ErrorAction Ignore }",
        "    $result += [string]::Join('', @($Global:__CotermShellIntegration.OriginalPrompt.Invoke()))",
        "    $result += ([char]27 + ']633;B' + [char]7)",
        "    return $result",
        "  }",
        "  function Global:PSConsoleHostReadLine {",
        "    $line = [string]$Global:__CotermShellIntegration.OriginalReadLine.Invoke()",
        "    $Global:__CotermShellIntegration.InExecution = $true",
        "    [Console]::Write([char]27 + ']633;E;' + (__CotermEscape $line) + [char]7 + [char]27 + ']633;C' + [char]7)",
        "    return $line",
        "  }",
        "}",
    ]
    .join("; ")
}

// A missing Store install used to be indistinguishable from an uninitialized
// cache, so every non-MSI pwsh launch started Windows PowerShell just to run
// Get-AppxPackage. Negative results are valid too, but expire so an install or
// repair is discovered without restarting Coterm. Positive paths retain the
// original per-launch revalidation because Store updates replace their directory.
#[cfg(any(windows, test))]
const STORE_PWSH_NEGATIVE_TTL: Duration = Duration::from_secs(30);

#[cfg(any(windows, test))]
#[derive(Clone)]
struct StorePwshCacheEntry {
    executable: Option<String>,
    queried_at: Instant,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct StorePwshCache {
    entries: BTreeMap<String, StorePwshCacheEntry>,
}

#[cfg(any(windows, test))]
impl StorePwshCache {
    fn get_or_query(
        &mut self,
        system_root: &str,
        now: Instant,
        exists: &dyn Fn(&str) -> bool,
        query: &dyn Fn() -> Option<String>,
    ) -> Option<String> {
        if let Some(entry) = self.entries.get(system_root).cloned() {
            match entry.executable {
                Some(executable) if exists(&executable) => return Some(executable),
                Some(_) => {}
                None if now.saturating_duration_since(entry.queried_at)
                    < STORE_PWSH_NEGATIVE_TTL =>
                {
                    return None;
                }
                None => {}
            }
        }

        // Keep the mutex held by the caller during this query: concurrent cold
        // launches then share one powershell.exe spawn instead of stampedes.
        let discovered = query();
        self.entries.insert(
            system_root.to_owned(),
            StorePwshCacheEntry {
                executable: discovered.clone(),
                queried_at: now,
            },
        );
        discovered
    }
}

#[cfg(windows)]
static STORE_PWSH_CACHE: std::sync::Mutex<StorePwshCache> = std::sync::Mutex::new(StorePwshCache {
    entries: BTreeMap::new(),
});

#[cfg(windows)]
fn query_store_pwsh(env: &BTreeMap<String, String>) -> Option<String> {
    let system_root = env
        .get("SystemRoot")
        .map_or("C:\\Windows", String::as_str)
        .to_owned();
    STORE_PWSH_CACHE
        .lock()
        .expect("Store pwsh cache mutex poisoned")
        .get_or_query(
            &system_root,
            Instant::now(),
            &|path| Path::new(path).is_file(),
            &|| query_store_pwsh_uncached(env),
        )
}

#[cfg(windows)]
fn query_store_pwsh_uncached(env: &BTreeMap<String, String>) -> Option<String> {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use coterm_security::NoConsoleWindow;
    use wait_timeout::ChildExt;

    let system_root = env.get("SystemRoot").map_or("C:\\Windows", String::as_str);
    let powershell = windows_join(
        system_root,
        "System32\\WindowsPowerShell\\v1.0\\powershell.exe",
    );
    let mut child = Command::new(powershell).no_console_window()
        .args([
            "-NoProfile",
            "-Command",
            "(Get-AppxPackage -Name Microsoft.PowerShell -ErrorAction SilentlyContinue | Select-Object -Last 1).InstallLocation",
        ])
        .stdin(Stdio::null())
        .env_clear()
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let status = match child.wait_timeout(Duration::from_secs(10)).ok()? {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    if !status.success() {
        return None;
    }
    let mut output = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut output).ok()?;
    let location = output.lines().rfind(|line| !line.trim().is_empty())?.trim();
    let executable = windows_join(location, "pwsh.exe");
    Path::new(&executable).is_file().then_some(executable)
}

#[cfg(not(windows))]
fn query_store_pwsh(_env: &BTreeMap<String, String>) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    // These absolute /bin paths and Path::join semantics are Linux-specific;
    // the Windows resolver suite below is platform-independent.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_default_prefers_login_shell_and_falls_back_to_bash() {
        let environment = env(&[("SHELL", "/bin/zsh"), ("PATH", "/bin")]);
        let resolution = resolve_shell_for(
            ShellProfile::Bash,
            &environment,
            ShellPlatform::Unix,
            &|path| path == "/bin/zsh",
            Some("/does/not/exist".to_owned()),
            &|| None,
        )
        .expect("login shell should resolve");
        assert_eq!(resolution.executable, "/bin/zsh");
        assert_eq!(resolution.kind, ShellKind::Zsh);
        assert_eq!(resolution.args, ["-l", "-i"]);

        let resolution = resolve_shell_for(
            ShellProfile::Bash,
            &env(&[("SHELL", "/missing"), ("PATH", "/missing")]),
            ShellPlatform::Unix,
            &|path| path == "/bin/bash",
            None,
            &|| None,
        )
        .expect("bash fallback should resolve");
        assert_eq!(resolution.executable, "/bin/bash");
        assert_eq!(
            resolution.attempted,
            ["/missing", "/missing/bash", "/bin/bash"]
        );
    }

    #[test]
    fn windows_powershell_is_not_silently_upgraded() {
        let environment = env(&[("SystemRoot", "D:\\Windows"), ("PATH", "E:\\Tools")]);
        let error = resolve_shell_for(
            ShellProfile::Powershell,
            &environment,
            ShellPlatform::Windows,
            &|_| false,
            None,
            &|| Some("E:\\Tools\\pwsh.exe".to_owned()),
        )
        .expect_err("PowerShell 5.1 must be resolved independently");
        assert!(error.to_string().contains("D:\\Windows\\System32"));
        assert!(error.to_string().contains("E:\\Tools\\powershell.exe"));
    }

    #[test]
    fn windows_pwsh_preserves_store_and_bare_name_fallbacks() {
        let resolution = resolve_shell_for(
            ShellProfile::Pwsh,
            &env(&[]),
            ShellPlatform::Windows,
            &|_| false,
            None,
            &|| Some("C:\\Store\\pwsh.exe".to_owned()),
        )
        .expect("Store resolution should work");
        assert_eq!(resolution.executable, "C:\\Store\\pwsh.exe");
        assert!(resolution.args.contains(&"-NoExit".to_owned()));

        let resolution = resolve_shell_for(
            ShellProfile::Pwsh,
            &env(&[]),
            ShellPlatform::Windows,
            &|_| false,
            None,
            &|| None,
        )
        .expect("app-exec aliases require bare-name passthrough");
        assert_eq!(resolution.executable, "pwsh.exe");
    }

    #[test]
    fn windows_pwsh_test_isolation_disables_user_profile() {
        fn resolve(environment: &BTreeMap<String, String>) -> ShellResolution {
            resolve_shell_for(
                ShellProfile::Pwsh,
                environment,
                ShellPlatform::Windows,
                &|_| false,
                None,
                &|| None,
            )
            .expect("pwsh resolution should work")
        }
        let normal = resolve(&env(&[]));
        assert!(!normal.args.contains(&"-NoProfile".to_owned()));

        let isolated = resolve(&env(&[("COTERM_TEST_DISABLE_PWSH_PROFILE", "1")]));
        assert_eq!(isolated.args[0..3], ["-NoLogo", "-NoProfile", "-NoExit"]);
    }

    #[test]
    fn store_pwsh_negative_cache_expires_and_is_scoped_to_system_root() {
        use std::cell::Cell;

        let started = Instant::now();
        let queries = Cell::new(0);
        let query = || {
            queries.set(queries.get() + 1);
            None
        };
        let mut cache = StorePwshCache::default();

        assert_eq!(
            cache.get_or_query("C:\\Windows", started, &|_| false, &query),
            None
        );
        assert_eq!(
            cache.get_or_query(
                "C:\\Windows",
                started + STORE_PWSH_NEGATIVE_TTL - Duration::from_millis(1),
                &|_| false,
                &query,
            ),
            None
        );
        assert_eq!(queries.get(), 1, "a cache miss retried a PowerShell spawn");

        assert_eq!(
            cache.get_or_query("D:\\Windows", started, &|_| false, &query),
            None
        );
        assert_eq!(queries.get(), 2, "a different host environment was reused");
        assert_eq!(
            cache.get_or_query(
                "C:\\Windows",
                started + STORE_PWSH_NEGATIVE_TTL,
                &|_| false,
                &query,
            ),
            None
        );
        assert_eq!(
            queries.get(),
            3,
            "a missing install never became discoverable"
        );
    }

    #[test]
    fn store_pwsh_positive_cache_revalidates_and_coalesces_queries() {
        use std::cell::Cell;

        const EXECUTABLE: &str = "C:\\Store\\pwsh.exe";
        const REPLACEMENT: &str = "C:\\StoreUpdated\\pwsh.exe";
        let started = Instant::now();
        let queries = Cell::new(0);
        let query = || {
            queries.set(queries.get() + 1);
            Some(if queries.get() == 1 {
                EXECUTABLE.to_owned()
            } else {
                REPLACEMENT.to_owned()
            })
        };
        let installed = Cell::new(true);
        let exists = |path: &str| installed.get() && path == EXECUTABLE;
        let mut cache = StorePwshCache::default();

        for elapsed in [0, 1, 2] {
            assert_eq!(
                cache.get_or_query(
                    "C:\\Windows",
                    started + Duration::from_secs(elapsed),
                    &exists,
                    &query,
                ),
                Some(EXECUTABLE.to_owned())
            );
        }
        assert_eq!(
            queries.get(),
            1,
            "cached positives repeated Get-AppxPackage"
        );

        installed.set(false);
        assert_eq!(
            cache.get_or_query("C:\\Windows", started, &exists, &query),
            Some(REPLACEMENT.to_owned())
        );
        assert_eq!(
            queries.get(),
            2,
            "a stale Store directory was not revalidated"
        );
    }
}
