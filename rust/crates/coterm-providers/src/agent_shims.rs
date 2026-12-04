//! Generated, trusted launchers for interactive coding-agent profiles.
//!
//! PowerShell bodies match Electron's `agent-shims.ts`; POSIX launchers carry
//! the same profile/model/environment boundaries into bash/zsh. Secrets are
//! written only inside the channel-owned user-data directory and are never
//! logged. Codex Team template setup remains the P6.9 owning boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use crate::{
    agent_launch::{LaunchDialect, quote},
    codex_profiles::{
        CodexHome, codex_provider_config_values, resolve_codex_auth_token, resolve_codex_base_url,
        resolve_codex_profile_spec,
    },
    profiles_config::{DEFAULT_AUTH_TOKEN, ProfileTable, build_profile_env},
};

pub const CODEX_AGENT_PROFILES: [&str; 5] = [
    "codex-local-main",
    "codex-local-long",
    "codex-local-long2",
    "codex-local-kimi",
    "codex-local-deepseek",
];
pub const AGY_AGENT_PROFILES: [(&str, Option<&str>); 6] = [
    ("agy", None),
    ("agy-gemini-neon", Some("gemini-4-neon-high")),
    ("agy-gemini-carbon", Some("gemini-4-carbon-high")),
    ("agy-gemini-hydrogen", Some("gemini-4-hydrogen-high")),
    ("agy-claude-opus", Some("claude-opus-5-5-high")),
    ("agy-claude-sonnet", Some("claude-sonnet-5-5-high")),
];
pub const EXTRA_SHIM_PROFILES: [&str; 3] = ["claude-official", "codex-official", "gemini"];
const CODEX_NO_UPDATE_CONFIG: &str = "check_for_update_on_startup=false";
const JUNK_TEMP_MARKERS: [&str; 2] = ["coterm-action", "ai-terminal-packaged-e2e"];

pub(crate) fn agy_model(profile: &str) -> Option<Option<&'static str>> {
    AGY_AGENT_PROFILES
        .into_iter()
        .find_map(|(id, model)| (id == profile).then_some(model))
}

/// Local API-launchable profiles plus the static free Codex roster.
pub fn supported_agent_profiles_for(profiles: &ProfileTable) -> Vec<String> {
    let mut supported = profiles
        .iter()
        .filter(|(id, profile)| valid_profile_id(id) && profile.local)
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    supported.extend(CODEX_AGENT_PROFILES.map(str::to_owned));
    supported.into_iter().collect()
}

/// Every active Claude/Codex profile plus the interactive paid/local extras.
pub fn all_shim_profiles_for(profiles: &ProfileTable) -> Vec<String> {
    let mut shimmed = profiles.keys().cloned().collect::<BTreeSet<_>>();
    shimmed.extend(CODEX_AGENT_PROFILES.map(str::to_owned));
    shimmed.extend(EXTRA_SHIM_PROFILES.map(str::to_owned));
    shimmed.extend(AGY_AGENT_PROFILES.map(|(id, _)| id.to_owned()));
    shimmed.into_iter().collect()
}

pub fn private_codex_home_profiles_for(profiles: &ProfileTable) -> Result<Vec<String>, String> {
    all_shim_profiles_for(profiles)
        .into_iter()
        .filter_map(|profile| {
            resolve_codex_profile_spec(&profile, Some(profiles))
                .map(|spec| {
                    spec.is_some_and(|spec| spec.home == CodexHome::Private)
                        .then_some(profile)
                })
                .transpose()
        })
        .collect()
}

pub fn codex_home_for_profile(
    user_data_path: &Path,
    profile: &str,
    profiles: &ProfileTable,
) -> Result<Option<PathBuf>, String> {
    Ok(private_codex_home_profiles_for(profiles)?
        .contains(&profile.to_owned())
        .then(|| user_data_path.join("codex-homes").join(profile)))
}

/// Re-derived on every call so hot-registered custom Codex homes cannot drift
/// from the writer that seeded them.
pub fn codex_profile_homes_for(
    user_data_path: &Path,
    profiles: &ProfileTable,
) -> Result<BTreeMap<String, PathBuf>, String> {
    private_codex_home_profiles_for(profiles)?
        .into_iter()
        .map(|profile| {
            let path = user_data_path.join("codex-homes").join(&profile);
            Ok((profile, path))
        })
        .collect()
}

/// Codex Team config bootstrap knobs. Present only when the caller resolved a
/// bundled template dir; absent means the shim generator skips the bootstrap
/// entirely (unit tests and headless callers keep the old behaviour).
#[derive(Clone, Debug)]
pub struct CodexTeamShimOptions {
    pub template_dir: PathBuf,
    /// Node-compatible executable written into the template. Falls back to
    /// `node` on PATH, never the Tauri GUI executable.
    pub exec_path: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
}

impl CodexTeamShimOptions {
    pub fn new(template_dir: impl Into<PathBuf>) -> Self {
        Self {
            template_dir: template_dir.into(),
            exec_path: None,
            codex_dir: None,
        }
    }
}

/// Process-local development paths; none are renderer-controlled.
#[derive(Clone, Debug, Default)]
pub struct AgentShimPaths {
    pub proxy_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub codex_long_home: Option<PathBuf>,
    pub private_home_overrides: BTreeMap<String, PathBuf>,
    pub gemini_key_file: Option<PathBuf>,
    pub codex_team: Option<CodexTeamShimOptions>,
}

impl AgentShimPaths {
    pub fn from_process() -> Self {
        let mut private_home_overrides = BTreeMap::new();
        for (profile, key) in [
            ("codex-local-long2", "COTERM_CODEX_LOCAL_LONG2_HOME"),
            ("codex-local-main", "COTERM_CODEX_GLM_HOME"),
            ("codex-local-max", "COTERM_CODEX_LOCAL_MAX_HOME"),
        ] {
            if let Some(path) = trimmed_env_path(key) {
                private_home_overrides.insert(profile.to_owned(), path);
            }
        }
        Self {
            proxy_dir: trimmed_env_path("COTERM_PROXY_DIR"),
            codex_home: trimmed_env_path("COTERM_CODEX_HOME"),
            codex_long_home: trimmed_env_path("COTERM_CODEX_LONG_HOME"),
            private_home_overrides,
            gemini_key_file: trimmed_env_path("COTERM_GEMINI_KEY_FILE"),
            codex_team: None,
        }
    }

    pub(crate) fn private_codex_home_override(&self, profile: &str) -> Option<PathBuf> {
        self.private_home_overrides.get(profile).cloned()
    }
}

fn trimmed_env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Regenerate all profile launchers from the same active table. PATH injection
/// is intentionally separate: TerminalBridge prepends the result to its own
/// sanitized child environment and never mutates process-global state here.
pub fn ensure_agent_shims(
    user_data_path: &Path,
    proxy_url: &str,
    profiles: &ProfileTable,
    paths: &AgentShimPaths,
) -> io::Result<PathBuf> {
    let directory = user_data_path.join("agent-launchers");
    fs::create_dir_all(&directory)?;
    for profile in all_shim_profiles_for(profiles) {
        if !valid_profile_id(&profile) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid agent profile id for launcher generation",
            ));
        }
        let codex_home = user_data_path.join("codex-homes").join(&profile);
        let spec =
            resolve_codex_profile_spec(&profile, Some(profiles)).map_err(io::Error::other)?;
        if spec
            .as_ref()
            .is_some_and(|spec| spec.home == CodexHome::Private)
        {
            fs::create_dir_all(&codex_home)?;
            ensure_codex_yolo_config(&codex_home)?;
        }
        // Codex Team bootstrap: official-home profiles using the codex-team
        // config profile get ~/.codex/codex-team.config.toml rendered from the
        // bundled template. Best-effort — a failed render never breaks shim
        // generation, and callers without a template dir (tests) skip cleanly.
        if let Some(team) = paths.codex_team.as_ref()
            && spec.as_ref().is_some_and(|spec| {
                spec.home == CodexHome::Official
                    && spec.config_profile.as_deref() == Some("codex-team")
            })
        {
            // This file starts a JavaScript bridge. Never point it at the
            // Tauri GUI executable, which would recursively launch Coterm.
            let exec_path = team
                .exec_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("node"));
            let status = crate::codex_team_setup::ensure_codex_team_config(
                &crate::codex_team_setup::CodexTeamSetupOptions {
                    template_dir: &team.template_dir,
                    exec_path: &exec_path,
                    proxy_url,
                    codex_dir: team.codex_dir.as_deref(),
                },
            );
            tracing::info!(
                target: "provider",
                event = "codex-team.config.envelope",
                status = status.as_str(),
                "Codex Team config setup attempted."
            );
        }
        write_powershell(
            &directory.join(format!("{profile}.ps1")),
            &render_powershell_shim(&profile, proxy_url, &codex_home, profiles, paths)?,
        )?;
        let target = directory.join(&profile);
        fs::write(
            &target,
            render_posix_shim(&profile, proxy_url, &codex_home, profiles, paths)?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(directory)
}

fn valid_profile_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (2..=41).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn write_powershell(target: &Path, content: &str) -> io::Result<()> {
    let mut bytes = vec![0xef, 0xbb, 0xbf];
    bytes.extend_from_slice(content.as_bytes());
    fs::write(target, bytes)
}

fn ensure_codex_yolo_config(codex_home: &Path) -> io::Result<()> {
    let target = codex_home.join("config.toml");
    let existing = match fs::read_to_string(&target) {
        Ok(existing) => existing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let preamble = existing
        .split("\n")
        .take_while(|line| !line.trim_start().starts_with('['))
        .collect::<Vec<_>>()
        .join("\n");
    let required = [
        ("approval_policy", "approval_policy = \"never\""),
        ("sandbox_mode", "sandbox_mode = \"danger-full-access\""),
        (
            "preferred_auth_method",
            "preferred_auth_method = \"apikey\"",
        ),
    ];
    let missing = required
        .into_iter()
        .filter(|(key, _)| {
            !preamble.lines().any(|line| {
                line.trim_start()
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
            })
        })
        .map(|(_, line)| line)
        .collect::<Vec<_>>();
    if !existing.is_empty() && missing.is_empty() {
        return Ok(());
    }
    let header = concat!(
        "# Coterm-managed defaults for this profile's private CODEX_HOME.\n",
        "# Keeps the window yolo (no approval prompts, no sandbox, network on);\n",
        "# the launcher flag alone does not survive the TUI's first-run trust flow.\n"
    );
    let content = if existing.is_empty() {
        format!("{header}{}\n", missing.join("\n"))
    } else {
        format!("{header}{}\n{existing}", missing.join("\n"))
    };
    fs::write(target, content)
}

/// Build a checked shim invocation. Only host-built UUID/task values reach this
/// function; their dialect-specific single-quote escaping keeps them as data.
pub(crate) fn shim_command(
    profile: &str,
    directory: &Path,
    resume: Option<&str>,
    task: Option<&str>,
    dialect: LaunchDialect,
) -> String {
    let (target, resume_flag, task_flag) = match dialect {
        LaunchDialect::PowerShell => (directory.join(format!("{profile}.ps1")), "-Resume", "-Task"),
        LaunchDialect::Posix => (directory.join(profile), "--resume", "--task"),
    };
    let target = target.to_string_lossy();
    let mut arguments = match dialect {
        LaunchDialect::PowerShell => vec!["&".to_owned(), quote(&target, dialect)],
        LaunchDialect::Posix => vec![quote(&target, dialect)],
    };
    if let Some(session) = resume {
        arguments.extend([resume_flag.to_owned(), quote(session, dialect)]);
    }
    if let Some(task) = task {
        arguments.extend([task_flag.to_owned(), quote(task, dialect)]);
    }
    arguments.join(" ")
}

/// Windows PATH cleanup shared with registry/process adapters. Entries outside
/// the supplied temp root are retained byte-for-byte.
pub fn prune_temp_launcher_entries<S: AsRef<str>>(entries: &[S], temp_root: &str) -> Vec<String> {
    let root = windows_normalized(temp_root);
    entries
        .iter()
        .map(AsRef::as_ref)
        .filter(|entry| {
            let value = windows_normalized(entry);
            !(value.starts_with(&root)
                && JUNK_TEMP_MARKERS
                    .iter()
                    .any(|marker| value.contains(marker)))
        })
        .map(str::to_owned)
        .collect()
}

/// Build one PTY's PATH without touching the process environment. The current
/// instance always wins even when an older copy is already later in the PATH.
pub fn compose_windows_child_path(
    launcher_dir: &str,
    inherited_path: &str,
    temp_root: &str,
) -> String {
    let entries = prune_temp_launcher_entries(
        &inherited_path
            .split(';')
            .filter(|entry| !entry.trim().is_empty())
            .collect::<Vec<_>>(),
        temp_root,
    );
    prepend_unique_launcher(launcher_dir, entries).join(";")
}

/// Compose the stable channel's persistent User PATH. Only stale Coterm-style
/// launcher directories are removed: unrelated missing folders and the legacy
/// Coterm launcher are retained. The current stable launcher is first.
pub fn compose_windows_stable_user_path<F>(
    launcher_dir: &str,
    user_path: &str,
    mut directory_exists: F,
) -> String
where
    F: FnMut(&str) -> bool,
{
    let launcher_key = windows_normalized(launcher_dir);
    let mut entries = Vec::new();
    for entry in user_path
        .split(';')
        .filter(|entry| !entry.trim().is_empty())
    {
        if windows_normalized(entry) == launcher_key {
            continue;
        }
        if is_agent_launcher_dir(entry)
            && !is_legacy_ai_terminal_launcher(entry)
            && !directory_exists(entry)
        {
            continue;
        }
        entries.push(entry.to_owned());
    }
    prepend_unique_launcher(launcher_dir, entries).join(";")
}

fn prepend_unique_launcher(launcher_dir: &str, entries: Vec<String>) -> Vec<String> {
    let launcher_key = windows_normalized(launcher_dir);
    std::iter::once(launcher_dir.to_owned())
        .chain(
            entries
                .into_iter()
                .filter(|entry| windows_normalized(entry) != launcher_key),
        )
        .collect()
}

fn is_agent_launcher_dir(entry: &str) -> bool {
    windows_normalized(entry)
        .trim_end_matches('\\')
        .ends_with("\\agent-launchers")
}

fn is_legacy_ai_terminal_launcher(entry: &str) -> bool {
    windows_normalized(entry)
        .trim_end_matches('\\')
        .ends_with("\\Coterm\\agent-launchers")
}

/// Prepend launchers only to the managed PTY environment. On Windows this also
/// removes stale temp/e2e launcher directories inherited from an older process.
pub fn prepend_agent_launcher_dir(
    launcher_dir: &Path,
    inherited: Option<&str>,
) -> io::Result<String> {
    #[cfg(windows)]
    {
        let temp_root = std::env::temp_dir().to_string_lossy().into_owned();
        Ok(compose_windows_child_path(
            &launcher_dir.to_string_lossy(),
            inherited.unwrap_or_default(),
            &temp_root,
        ))
    }
    #[cfg(not(windows))]
    {
        crate::cot_shims::prepend_launcher_dir(launcher_dir, inherited)
    }
}

/// Narrow HKCU Environment boundary. Tests can fake both reads and writes on
/// any host; no test needs to execute `reg.exe` or mutate a real User PATH.
pub trait WindowsUserPathStore {
    fn read_user_path(&self) -> io::Result<String>;
    fn write_user_path(&self, path: &str) -> io::Result<()>;
}

pub struct ProcessWindowsUserPathStore;

#[cfg(windows)]
impl WindowsUserPathStore for ProcessWindowsUserPathStore {
    fn read_user_path(&self) -> io::Result<String> {
        use std::process::{Command, Stdio};

        use coterm_security::NoConsoleWindow;

        let queried = Command::new("reg")
            .no_console_window()
            .args(["query", "HKCU\\Environment", "/v", "Path"])
            .stderr(Stdio::null())
            .output()?;
        // A missing Path value has the same empty starting point as Electron.
        Ok(if queried.status.success() {
            parse_windows_user_path(&String::from_utf8_lossy(&queried.stdout))
        } else {
            String::new()
        })
    }

    fn write_user_path(&self, path: &str) -> io::Result<()> {
        use std::process::{Command, Stdio};

        use coterm_security::NoConsoleWindow;

        let status = Command::new("reg")
            .no_console_window()
            .args([
                "add",
                "HKCU\\Environment",
                "/v",
                "Path",
                "/t",
                "REG_EXPAND_SZ",
                "/d",
                path,
                "/f",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "reg add exited with status {status}"
            )));
        }
        Ok(())
    }
}

/// Policy is checked before the registry read as well as before the write, so
/// beta and isolated application instances never touch the user's registry.
pub fn persist_agent_launcher_dir_with_registry<F>(
    allow_persistent_user_path: bool,
    launcher_dir: &Path,
    store: &dyn WindowsUserPathStore,
    directory_exists: F,
) -> io::Result<()>
where
    F: FnMut(&str) -> bool,
{
    if !allow_persistent_user_path {
        return Ok(());
    }
    let current = store.read_user_path()?;
    let updated = compose_windows_stable_user_path(
        &launcher_dir.to_string_lossy(),
        &current,
        directory_exists,
    );
    if updated != current {
        store.write_user_path(&updated)?;
    }
    Ok(())
}

/// Only the default stable desktop instance passes `true` here. This changes
/// HKCU only; each process owns its own generated files and child environment.
pub fn persist_agent_launcher_dir(
    launcher_dir: &Path,
    allow_persistent_user_path: bool,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        persist_agent_launcher_dir_with_registry(
            allow_persistent_user_path,
            launcher_dir,
            &ProcessWindowsUserPathStore,
            windows_directory_exists,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (launcher_dir, allow_persistent_user_path);
        Ok(())
    }
}

#[cfg(windows)]
fn windows_directory_exists(entry: &str) -> bool {
    let expanded = expand_windows_environment(entry);
    // Never discard a path whose environment variables cannot be resolved.
    expanded.contains('%') || Path::new(&expanded).is_dir()
}

#[cfg(windows)]
fn parse_windows_user_path(output: &str) -> String {
    output
        .lines()
        .find_map(|line| {
            let line = line.trim();
            let rest = line
                .get(..4)
                .filter(|name| name.eq_ignore_ascii_case("Path"))
                .map(|_| line[4..].trim_start())?;
            let boundary = rest.find(char::is_whitespace)?;
            let kind = &rest[..boundary];
            (kind.eq_ignore_ascii_case("REG_SZ") || kind.eq_ignore_ascii_case("REG_EXPAND_SZ"))
                .then(|| rest[boundary..].trim().to_owned())
        })
        .unwrap_or_default()
}

fn windows_normalized(value: &str) -> String {
    #[cfg(windows)]
    let value = expand_windows_environment(value);
    #[cfg(not(windows))]
    let value = value.to_owned();
    let normalized = value
        .trim()
        .trim_matches('"')
        .to_lowercase()
        .replace('/', "\\");
    if normalized.len() > 3 {
        normalized.trim_end_matches('\\').to_owned()
    } else {
        normalized
    }
}

#[cfg(windows)]
fn expand_windows_environment(value: &str) -> String {
    let mut output = String::new();
    let mut remainder = value;
    while let Some(start) = remainder.find('%') {
        output.push_str(&remainder[..start]);
        let after = &remainder[start + 1..];
        let Some(end) = after.find('%') else {
            output.push('%');
            output.push_str(after);
            return output;
        };
        let key = &after[..end];
        if key.is_empty() {
            output.push_str("%%");
        } else if let Ok(expanded) = std::env::var(key) {
            output.push_str(&expanded);
        } else {
            output.push('%');
            output.push_str(key);
            output.push('%');
        }
        remainder = &after[end + 1..];
    }
    output.push_str(remainder);
    output
}

fn render_powershell_shim(
    profile: &str,
    proxy_url: &str,
    codex_home: &Path,
    profiles: &ProfileTable,
    paths: &AgentShimPaths,
) -> io::Result<String> {
    let mut lines = vec![
        format!(
            "# Coterm agent launcher: {profile}. Regenerated at app start; edit profiles.json, not this file."
        ),
        if profile == "claude-official" {
            "param([string]$Resume = '', [string]$Task = '', [string]$SessionId = '', [string]$Model = '')".to_owned()
        } else {
            "param([string]$Resume = '', [string]$Task = '', [string]$SessionId = '')".to_owned()
        },
        "$ErrorActionPreference = 'Stop'".to_owned(),
    ];
    if let Some(proxy_dir) = paths.proxy_dir.as_ref().filter(|_| {
        supported_agent_profiles_for(profiles)
            .iter()
            .any(|candidate| candidate == profile)
    }) {
        let watchdog = proxy_dir.join("llm-proxy").join("proxy_watchdog.py");
        lines.push(format!(
            "if (-not (netstat -an | Select-String ':8787 .*LISTENING')) {{ Start-Process -WindowStyle Hidden -FilePath 'cmd.exe' -ArgumentList '/c', 'python', '\"{}\"'; Start-Sleep -Seconds 3 }}",
            watchdog.to_string_lossy().replace('\'', "''")
        ));
    }
    lines.extend(if profile == "gemini" {
        powershell_gemini_body(paths)
    } else if let Some(model) = agy_model(profile) {
        powershell_agy_body(model)
    } else if profile == "claude-official" {
        powershell_claude_official_body()
    } else if profile == "codex-official" {
        powershell_codex_official_body()
    } else if profile.starts_with("codex-") {
        powershell_codex_body(profile, proxy_url, codex_home, profiles, paths)?
    } else {
        powershell_claude_body(profile, proxy_url, profiles)
    });
    Ok(format!("{}\r\n", lines.join("\r\n")))
}

pub(crate) fn powershell_agy_lookup() -> Vec<String> {
    [
        "$agy = $null",
        "$agyCommand = Get-Command 'agy' -CommandType Application -All -ErrorAction SilentlyContinue | Where-Object { $_.Extension -in '.exe','.cmd','.bat' } | Select-Object -First 1",
        "if ($agyCommand) { $agy = $agyCommand.Source }",
        "if (-not $agy) { $candidate = Join-Path $env:LOCALAPPDATA 'agy\\bin\\agy.exe'; if (Test-Path -LiteralPath $candidate) { $agy = $candidate } }",
        "if (-not $agy) { Write-Host '[Coterm] 找不到 AGY CLI，請先安裝 Google Antigravity。' -ForegroundColor Yellow; return }",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn powershell_agy_body(model: Option<&str>) -> Vec<String> {
    let args = model.map_or_else(
        || "$cmdArgs = @('--dangerously-skip-permissions')".to_owned(),
        |model| {
            format!(
                "$cmdArgs = @('--model', '{}', '--dangerously-skip-permissions')",
                model.replace('\'', "''")
            )
        },
    );
    let mut lines = powershell_agy_lookup();
    lines.extend([
        args,
        "if ($Resume) { $cmdArgs += @('--conversation', $Resume) }".to_owned(),
        "if ($Task) { $cmdArgs += @('-p', $Task) }".to_owned(),
        "& $agy @cmdArgs".to_owned(),
    ]);
    lines
}

fn powershell_claude_official_body() -> Vec<String> {
    [
        "if (-not (Get-Command claude -ErrorAction SilentlyContinue)) { Write-Host '找不到 claude CLI（npm i -g @anthropic-ai/claude-code，或執行 claude auth login）' -ForegroundColor Yellow; return }",
        "$env:ANTHROPIC_BASE_URL=$null; $env:ANTHROPIC_AUTH_TOKEN=$null; $env:ANTHROPIC_MODEL=$null; $env:ANTHROPIC_SMALL_FAST_MODEL=$null",
        "$env:CLAUDE_CODE_WORKFLOWS='1'",
        "$env:CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS='1'",
        "$env:CLAUDE_CODE_DISABLE_AGENT_VIEW='1'",
        "$cmdArgs = @('--dangerously-skip-permissions', '--teammate-mode', 'in-process')",
        "if ($Model) { $cmdArgs = @('--model', $Model) + $cmdArgs }",
        "if ($Resume) { $cmdArgs += @('--resume', $Resume) }",
        "if ($SessionId) { $cmdArgs += @('--session-id', $SessionId) }",
        "if ($Task) { $cmdArgs += @('-p', $Task) }",
        "claude @cmdArgs",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn powershell_codex_official_body() -> Vec<String> {
    [
        "if (-not (Get-Command codex -ErrorAction SilentlyContinue)) { Write-Host '找不到 codex CLI（npm i -g @openai/codex，或執行 codex login）' -ForegroundColor Yellow; return }",
        "$env:CODEX_HOME=$null",
        "if ($Resume) { codex --dangerously-bypass-approvals-and-sandbox resume $Resume }",
        "else { codex --dangerously-bypass-approvals-and-sandbox }",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn powershell_gemini_body(paths: &AgentShimPaths) -> Vec<String> {
    let key_file = paths
        .gemini_key_file
        .clone()
        .unwrap_or_else(|| PathBuf::from("gemini-key.txt"));
    let key_file = key_file.to_string_lossy().replace('\'', "''");
    vec![
        "if (-not (Get-Command gemini -ErrorAction SilentlyContinue)) { Write-Host '找不到 gemini CLI（npm i -g @google/gemini-cli）' -ForegroundColor Yellow; return }".to_owned(),
        format!("if (Test-Path -LiteralPath '{key_file}') {{"),
        format!("  $env:GEMINI_API_KEY=@(((Get-Content -LiteralPath '{key_file}' | Where-Object {{ $_ -match 'AIza' }} | Select-Object -First 1) -replace '^[*]','').Trim())"),
        "} elseif (-not $env:GEMINI_API_KEY) {".to_owned(),
        "  Write-Host '[Coterm] Gemini key 檔不存在且 GEMINI_API_KEY 未設定' -ForegroundColor Yellow".to_owned(),
        "}".to_owned(),
        "gemini --yolo".to_owned(),
    ]
}

fn powershell_claude_body(profile: &str, proxy_url: &str, profiles: &ProfileTable) -> Vec<String> {
    let model = profiles
        .get(profile)
        .and_then(|profile| profile.model.clone())
        .unwrap_or_else(|| "claude-3-5-sonnet-latest".to_owned());
    let mut env = build_profile_env(profile, proxy_url, Some(profiles), None);
    env.insert(
        "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS".to_owned(),
        "1".to_owned(),
    );
    env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "1".to_owned());
    let mut lines = vec![
        "if (-not (Get-Command claude -ErrorAction SilentlyContinue)) { Write-Host '找不到 claude CLI（npm i -g @anthropic-ai/claude-code）' -ForegroundColor Yellow; return }".to_owned(),
    ];
    lines
        .extend(env.into_iter().map(|(key, value)| {
            format!("$env:{key}={}", quote(&value, LaunchDialect::PowerShell))
        }));
    lines.extend([
        format!("$cmdArgs = @('--model', '{}', '--dangerously-skip-permissions', '--teammate-mode', 'in-process')", model.replace('\'', "''")),
        "if ($Resume) { $cmdArgs += @('--resume', $Resume) }".to_owned(),
        "if ($SessionId) { $cmdArgs += @('--session-id', $SessionId) }".to_owned(),
        "if ($Task) { $cmdArgs += @('-p', $Task) }".to_owned(),
        "claude @cmdArgs".to_owned(),
    ]);
    lines
}

fn powershell_codex_body(
    profile: &str,
    proxy_url: &str,
    codex_home: &Path,
    profiles: &ProfileTable,
    paths: &AgentShimPaths,
) -> io::Result<Vec<String>> {
    let spec = resolve_codex_profile_spec(profile, Some(profiles)).map_err(io::Error::other)?;
    if let Some(spec) = spec
        .as_ref()
        .filter(|spec| spec.home == CodexHome::Official)
    {
        let profile_name = spec
            .config_profile
            .as_deref()
            .unwrap_or(profile)
            .replace('\'', "''");
        let missing = if spec.config_profile.as_deref() == Some("codex-team") {
            "Codex Team 設定檔不存在，請重開 Coterm 讓它自動產生".to_owned()
        } else {
            format!(
                "Codex 設定檔 ~/.codex/{profile_name}.config.toml 不存在，請確認檔案或在 Codex Team 設定新增此設定檔。"
            )
        };
        let config_profile = spec
            .config_profile
            .as_deref()
            .unwrap_or(profile)
            .replace('\'', "''");
        return Ok(vec![
            "$env:CODEX_HOME=$null".to_owned(),
            format!(
                "$profileToml = Join-Path $env:USERPROFILE ('.codex/{profile_name}.config.toml')"
            ),
            format!(
                "if (-not (Test-Path $profileToml)) {{ Write-Host '{}' -ForegroundColor Yellow; return }}",
                missing.replace('\'', "''")
            ),
            format!(
                "$cmdArgs = @('--profile', '{config_profile}', '-c', '{CODEX_NO_UPDATE_CONFIG}')"
            ),
            "if ($Resume) { $cmdArgs += @('resume', $Resume) }".to_owned(),
            "if ($Task) { $cmdArgs += $Task }".to_owned(),
            "codex @cmdArgs".to_owned(),
        ]);
    }
    let token =
        resolve_codex_auth_token(profile, spec.as_ref(), Some(profiles), DEFAULT_AUTH_TOKEN);
    let mut lines = vec![
        "if (-not (Get-Command codex -ErrorAction SilentlyContinue)) { Write-Host '找不到 codex CLI（npm i -g @openai/codex）' -ForegroundColor Yellow; return }".to_owned(),
    ];
    match spec.as_ref().map(|spec| &spec.home) {
        None => {
            if let Some(home) = &paths.codex_home {
                lines.push(format!(
                    "$env:CODEX_HOME={}",
                    quote(&home.to_string_lossy(), LaunchDialect::PowerShell)
                ));
            }
            lines.push(format!(
                "$env:GLM_API_KEY={}",
                quote(&token, LaunchDialect::PowerShell)
            ));
        }
        Some(CodexHome::Qwen) => {
            let home = paths.codex_long_home.clone().or_else(|| {
                paths
                    .proxy_dir
                    .as_ref()
                    .map(|directory| directory.join("codex_long"))
            });
            if let Some(home) = home {
                lines.push(format!(
                    "$env:CODEX_HOME={}",
                    quote(&home.to_string_lossy(), LaunchDialect::PowerShell)
                ));
            }
            let spec = spec.as_ref().expect("qwen spec");
            let key = spec.launcher_env_key.as_deref().unwrap_or(&spec.env_key);
            lines.push(format!(
                "$env:{key}={}",
                quote(&token, LaunchDialect::PowerShell)
            ));
        }
        Some(CodexHome::Private) => {
            let spec = spec.as_ref().expect("private spec");
            lines.push(format!(
                "$env:CODEX_HOME={}",
                quote(&codex_home.to_string_lossy(), LaunchDialect::PowerShell)
            ));
            lines.push(format!(
                "$env:{}={}",
                spec.env_key,
                quote(&token, LaunchDialect::PowerShell)
            ));
        }
        Some(CodexHome::Official) => unreachable!("official returned above"),
    }
    let config_args = spec
        .as_ref()
        .filter(|spec| spec.home != CodexHome::Qwen)
        .map(|spec| {
            codex_provider_config_values(
                spec,
                &resolve_codex_base_url(profile, proxy_url, Some(profiles)),
            )
            .into_iter()
            .flat_map(|value| {
                vec![
                    quote("-c", LaunchDialect::PowerShell),
                    quote(&value, LaunchDialect::PowerShell),
                ]
            })
            .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut initial = vec![
        quote(
            "--dangerously-bypass-approvals-and-sandbox",
            LaunchDialect::PowerShell,
        ),
        quote("-c", LaunchDialect::PowerShell),
        quote(CODEX_NO_UPDATE_CONFIG, LaunchDialect::PowerShell),
    ];
    initial.extend(config_args);
    lines.extend([
        format!("$cmdArgs = @({})", initial.join(", ")),
        "if ($Resume) { $cmdArgs += @('resume', $Resume); if ($Task) { $cmdArgs += $Task } }".to_owned(),
        "elseif ($Task) { $cmdArgs += @('exec', '--skip-git-repo-check', '--cd', $PWD.Path, $Task) }".to_owned(),
        "codex @cmdArgs".to_owned(),
    ]);
    Ok(lines)
}

fn render_posix_shim(
    profile: &str,
    proxy_url: &str,
    codex_home: &Path,
    profiles: &ProfileTable,
    paths: &AgentShimPaths,
) -> io::Result<String> {
    let mut lines = vec![
        "#!/usr/bin/env bash".to_owned(),
        format!("# Coterm agent launcher: {profile}. Regenerated; edit profiles.json, not this file."),
        "set -euo pipefail".to_owned(),
        "resume='' task='' session_id='' model_override=''".to_owned(),
        "while (($#)); do".to_owned(),
        "  case $1 in".to_owned(),
        "    --resume|--task|--session-id|--model) ".to_owned(),
        "      (($# >= 2)) || { printf '%s\\n' 'missing launcher argument value' >&2; exit 2; }".to_owned(),
        "      case $1 in --resume) resume=$2;; --task) task=$2;; --session-id) session_id=$2;; --model) model_override=$2;; esac".to_owned(),
        "      shift 2;;".to_owned(),
        "    *) printf '%s\\n' \"unknown launcher argument: $1\" >&2; exit 2;;".to_owned(),
        "  esac".to_owned(),
        "done".to_owned(),
    ];
    lines.extend(if profile == "gemini" {
        posix_gemini_body(paths)
    } else if let Some(model) = agy_model(profile) {
        posix_agy_body(model)
    } else if profile == "claude-official" {
        posix_claude_official_body()
    } else if profile == "codex-official" {
        posix_codex_official_body()
    } else if profile.starts_with("codex-") {
        posix_codex_body(profile, proxy_url, codex_home, profiles, paths)?
    } else {
        posix_claude_body(profile, proxy_url, profiles)
    });
    Ok(format!("{}\n", lines.join("\n")))
}

pub(crate) fn posix_agy_lookup() -> Vec<String> {
    [
        "agy=''".to_owned(),
        "agy_shim_dir=''".to_owned(),
        "agy_source=${BASH_SOURCE[0]:-}".to_owned(),
        "agy_source_dir=.".to_owned(),
        "if [[ $agy_source == */* ]]; then agy_source_dir=${agy_source%/*}; [[ -n $agy_source_dir ]] || agy_source_dir=/; fi".to_owned(),
        "if [[ -n $agy_source ]]; then agy_shim_dir=$(cd -- \"$agy_source_dir\" 2>/dev/null && pwd -P) || agy_shim_dir=''; fi".to_owned(),
        "IFS=':' read -r -a agy_path_entries <<< \"${PATH:-}\"".to_owned(),
        r#"for agy_dir in "${agy_path_entries[@]}"; do
  [[ -n $agy_dir ]] || agy_dir='.'
  agy_dir=$(cd -- "$agy_dir" 2>/dev/null && pwd -P) || continue
  [[ -z $agy_shim_dir || $agy_dir != "$agy_shim_dir" ]] || continue
  if [[ -f $agy_dir/agy && -x $agy_dir/agy ]]; then agy=$agy_dir/agy; break; fi
done"#
            .to_owned(),
        "if [[ -z $agy && -n ${HOME:-} && -f $HOME/.local/bin/agy && -x $HOME/.local/bin/agy ]]; then agy=$HOME/.local/bin/agy; fi".to_owned(),
        "[[ -n $agy ]] || { printf '%s\\n' '[Coterm] 找不到 AGY CLI，請先安裝 Google Antigravity。'; exit 0; }".to_owned(),
    ]
    .into_iter()
    .collect()
}

fn posix_agy_body(model: Option<&str>) -> Vec<String> {
    let args = model.map_or_else(
        || "cmd_args=(--dangerously-skip-permissions)".to_owned(),
        |model| {
            format!(
                "cmd_args=(--model {} --dangerously-skip-permissions)",
                quote(model, LaunchDialect::Posix)
            )
        },
    );
    let mut lines = posix_agy_lookup();
    lines.extend([
        args,
        "[[ -z $resume ]] || cmd_args+=(--conversation \"$resume\")".to_owned(),
        "[[ -z $task ]] || cmd_args+=(-p \"$task\")".to_owned(),
        "\"$agy\" \"${cmd_args[@]}\"".to_owned(),
    ]);
    lines
}

fn posix_claude_official_body() -> Vec<String> {
    [
        "command -v claude >/dev/null 2>&1 || { printf '%s\\n' '找不到 claude CLI（npm i -g @anthropic-ai/claude-code，或執行 claude auth login）'; exit 0; }",
        "unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN ANTHROPIC_MODEL ANTHROPIC_SMALL_FAST_MODEL",
        "export CLAUDE_CODE_WORKFLOWS='1' CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS='1' CLAUDE_CODE_DISABLE_AGENT_VIEW='1'",
        "cmd_args=(--dangerously-skip-permissions --teammate-mode in-process)",
        "[[ -z $model_override ]] || cmd_args=(--model \"$model_override\" \"${cmd_args[@]}\")",
        "[[ -z $resume ]] || cmd_args+=(--resume \"$resume\")",
        "[[ -z $session_id ]] || cmd_args+=(--session-id \"$session_id\")",
        "[[ -z $task ]] || cmd_args+=(-p \"$task\")",
        "claude \"${cmd_args[@]}\"",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn posix_codex_official_body() -> Vec<String> {
    [
        "command -v codex >/dev/null 2>&1 || { printf '%s\\n' '找不到 codex CLI（npm i -g @openai/codex，或執行 codex login）'; exit 0; }",
        "unset CODEX_HOME",
        "if [[ -n $resume ]]; then codex --dangerously-bypass-approvals-and-sandbox resume \"$resume\"; else codex --dangerously-bypass-approvals-and-sandbox; fi",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn posix_gemini_body(paths: &AgentShimPaths) -> Vec<String> {
    let key_file = paths
        .gemini_key_file
        .clone()
        .unwrap_or_else(|| PathBuf::from("gemini-key.txt"));
    let key_file = quote(&key_file.to_string_lossy(), LaunchDialect::Posix);
    vec![
        "command -v gemini >/dev/null 2>&1 || { printf '%s\\n' '找不到 gemini CLI（npm i -g @google/gemini-cli）'; exit 0; }".to_owned(),
        format!("if [[ -f {key_file} ]]; then"),
        format!("  gemini_line=$(grep -m1 'AIza' -- {key_file} || true)"),
        "  gemini_line=${gemini_line#\\*}".to_owned(),
        "  gemini_line=${gemini_line#\"${gemini_line%%[![:space:]]*}\"}".to_owned(),
        "  gemini_line=${gemini_line%\"${gemini_line##*[![:space:]]}\"}".to_owned(),
        "  export GEMINI_API_KEY=$gemini_line".to_owned(),
        "elif [[ -z ${GEMINI_API_KEY:-} ]]; then".to_owned(),
        "  printf '%s\\n' '[Coterm] Gemini key 檔不存在且 GEMINI_API_KEY 未設定'".to_owned(),
        "fi".to_owned(),
        "gemini --yolo".to_owned(),
    ]
}

fn posix_claude_body(profile: &str, proxy_url: &str, profiles: &ProfileTable) -> Vec<String> {
    let model = profiles
        .get(profile)
        .and_then(|profile| profile.model.clone())
        .unwrap_or_else(|| "claude-3-5-sonnet-latest".to_owned());
    let mut env = build_profile_env(profile, proxy_url, Some(profiles), None);
    env.insert(
        "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS".to_owned(),
        "1".to_owned(),
    );
    env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "1".to_owned());
    let mut lines = vec![
        "command -v claude >/dev/null 2>&1 || { printf '%s\\n' '找不到 claude CLI（npm i -g @anthropic-ai/claude-code）'; exit 0; }".to_owned(),
    ];
    lines.extend(
        env.into_iter()
            .map(|(key, value)| format!("export {key}={}", quote(&value, LaunchDialect::Posix))),
    );
    lines.extend([
        format!(
            "cmd_args=(--model {} --dangerously-skip-permissions --teammate-mode in-process)",
            quote(&model, LaunchDialect::Posix)
        ),
        "[[ -z $resume ]] || cmd_args+=(--resume \"$resume\")".to_owned(),
        "[[ -z $session_id ]] || cmd_args+=(--session-id \"$session_id\")".to_owned(),
        "[[ -z $task ]] || cmd_args+=(-p \"$task\")".to_owned(),
        "claude \"${cmd_args[@]}\"".to_owned(),
    ]);
    lines
}

fn posix_codex_body(
    profile: &str,
    proxy_url: &str,
    codex_home: &Path,
    profiles: &ProfileTable,
    paths: &AgentShimPaths,
) -> io::Result<Vec<String>> {
    let spec = resolve_codex_profile_spec(profile, Some(profiles)).map_err(io::Error::other)?;
    if let Some(spec) = spec
        .as_ref()
        .filter(|spec| spec.home == CodexHome::Official)
    {
        let profile_name = spec.config_profile.as_deref().unwrap_or(profile);
        let missing = if spec.config_profile.as_deref() == Some("codex-team") {
            "Codex Team 設定檔不存在，請重開 Coterm 讓它自動產生".to_owned()
        } else {
            format!(
                "Codex 設定檔 ~/.codex/{profile_name}.config.toml 不存在，請確認檔案或在 Codex Team 設定新增此設定檔。"
            )
        };
        return Ok(vec![
            "unset CODEX_HOME".to_owned(),
            format!("profile_toml=\"${{HOME}}/.codex/{profile_name}.config.toml\""),
            format!("if [[ ! -f $profile_toml ]]; then printf '%s\\n' {}; exit 0; fi", quote(&missing, LaunchDialect::Posix)),
            "command -v codex >/dev/null 2>&1 || { printf '%s\\n' '找不到 codex CLI（npm i -g @openai/codex）'; exit 0; }".to_owned(),
            format!("cmd_args=(--profile {} -c {})", quote(profile_name, LaunchDialect::Posix), quote(CODEX_NO_UPDATE_CONFIG, LaunchDialect::Posix)),
            "[[ -z $resume ]] || cmd_args+=(resume \"$resume\")".to_owned(),
            "if [[ -n $task && -z $resume ]]; then cmd_args+=(exec --skip-git-repo-check --cd \"$PWD\" \"$task\"); elif [[ -n $task ]]; then cmd_args+=(\"$task\"); fi".to_owned(),
            "codex \"${cmd_args[@]}\"".to_owned(),
        ]);
    }
    let token =
        resolve_codex_auth_token(profile, spec.as_ref(), Some(profiles), DEFAULT_AUTH_TOKEN);
    let mut lines = vec![
        "command -v codex >/dev/null 2>&1 || { printf '%s\\n' '找不到 codex CLI（npm i -g @openai/codex）'; exit 0; }".to_owned(),
    ];
    match spec.as_ref().map(|spec| &spec.home) {
        None => {
            if let Some(home) = &paths.codex_home {
                lines.push(format!(
                    "export CODEX_HOME={}",
                    quote(&home.to_string_lossy(), LaunchDialect::Posix)
                ));
            }
            lines.push(format!(
                "export GLM_API_KEY={}",
                quote(&token, LaunchDialect::Posix)
            ));
        }
        Some(CodexHome::Qwen) => {
            let home = paths.codex_long_home.clone().or_else(|| {
                paths
                    .proxy_dir
                    .as_ref()
                    .map(|directory| directory.join("codex_long"))
            });
            if let Some(home) = home {
                lines.push(format!(
                    "export CODEX_HOME={}",
                    quote(&home.to_string_lossy(), LaunchDialect::Posix)
                ));
            }
            let spec = spec.as_ref().expect("qwen spec");
            let key = spec.launcher_env_key.as_deref().unwrap_or(&spec.env_key);
            lines.push(format!(
                "export {key}={}",
                quote(&token, LaunchDialect::Posix)
            ));
        }
        Some(CodexHome::Private) => {
            let spec = spec.as_ref().expect("private spec");
            lines.push(format!(
                "export CODEX_HOME={}",
                quote(&codex_home.to_string_lossy(), LaunchDialect::Posix)
            ));
            lines.push(format!(
                "export {}={}",
                spec.env_key,
                quote(&token, LaunchDialect::Posix)
            ));
        }
        Some(CodexHome::Official) => unreachable!("official returned above"),
    }
    let mut initial = vec![
        "--dangerously-bypass-approvals-and-sandbox".to_owned(),
        "-c".to_owned(),
        quote(CODEX_NO_UPDATE_CONFIG, LaunchDialect::Posix),
    ];
    if let Some(spec) = spec.as_ref().filter(|spec| spec.home != CodexHome::Qwen) {
        initial.extend(
            codex_provider_config_values(
                spec,
                &resolve_codex_base_url(profile, proxy_url, Some(profiles)),
            )
            .into_iter()
            .flat_map(|value| ["-c".to_owned(), quote(&value, LaunchDialect::Posix)]),
        );
    }
    lines.extend([
        format!("cmd_args=({})", initial.join(" ")),
        "if [[ -n $resume ]]; then cmd_args+=(resume \"$resume\"); [[ -z $task ]] || cmd_args+=(\"$task\"); elif [[ -n $task ]]; then cmd_args+=(exec --skip-git-repo-check --cd \"$PWD\" \"$task\"); fi".to_owned(),
        "codex \"${cmd_args[@]}\"".to_owned(),
    ]);
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use tempfile::TempDir;

    use crate::{
        agent_launch::LaunchDialect,
        profiles_config::{ClaudeProfile, build_active_profiles, default_profiles},
    };

    use super::{
        AgentShimPaths, CodexTeamShimOptions, WindowsUserPathStore, all_shim_profiles_for,
        codex_home_for_profile, codex_profile_homes_for, compose_windows_child_path,
        ensure_agent_shims, persist_agent_launcher_dir_with_registry,
        private_codex_home_profiles_for, prune_temp_launcher_entries, shim_command,
        supported_agent_profiles_for,
    };

    fn generated(profiles: &crate::profiles_config::ProfileTable) -> (TempDir, PathBuf) {
        let temp = TempDir::new().unwrap();
        let dir = ensure_agent_shims(
            temp.path(),
            "http://127.0.0.1:8787",
            profiles,
            &AgentShimPaths::default(),
        )
        .unwrap();
        (temp, dir)
    }

    #[test]
    fn profiles_and_detection_shims_cover_active_and_free_profiles_without_paid_api_access() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("hot-model".to_owned());
        let profiles =
            build_active_profiles(Some(&crate::profiles_config::ProfileTable::from([(
                "claude-hot".to_owned(),
                custom,
            )])));
        let shimmed = all_shim_profiles_for(&profiles);
        for id in [
            "claude-hot",
            "codex-local-main",
            "codex-official",
            "gemini",
            "agy",
            "agy-claude-opus",
        ] {
            assert!(shimmed.iter().any(|profile| profile == id));
        }
        let supported = supported_agent_profiles_for(&profiles);
        assert!(supported.iter().any(|profile| profile == "claude-hot"));
        assert!(
            supported
                .iter()
                .any(|profile| profile == "codex-local-main")
        );
        assert!(!supported.iter().any(|profile| profile == "claude-official"));
        assert!(!shimmed.iter().any(|profile| profile == "codex-local-max"));
        assert!(!supported.iter().any(|profile| profile == "codex-team"));
        let invalid = build_active_profiles(Some(&crate::profiles_config::ProfileTable::from([(
            "BAD_PROFILE".to_owned(),
            ClaudeProfile::new(true),
        )])));
        assert!(
            !supported_agent_profiles_for(&invalid)
                .iter()
                .any(|profile| profile == "BAD_PROFILE")
        );
    }

    #[test]
    fn profiles_and_detection_shims_generate_bom_crlf_and_executable_posix_files() {
        let profiles = default_profiles();
        let (temp, dir) = generated(&profiles);
        for profile in all_shim_profiles_for(&profiles) {
            let ps = fs::read(dir.join(format!("{profile}.ps1"))).unwrap();
            assert!(ps.starts_with(&[0xef, 0xbb, 0xbf]), "{profile}");
            let ps = String::from_utf8(ps[3..].to_vec()).unwrap();
            assert!(ps.ends_with("\r\n"));
            assert!(!ps.replace("\r\n", "").contains('\r'));
            let posix = fs::read_to_string(dir.join(&profile)).unwrap();
            assert!(posix.starts_with("#!/usr/bin/env bash\n"), "{profile}");
            assert!(!posix.contains('\r'));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(dir.join(&profile))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }
        }
        let private_root = temp.path().join("codex-homes");
        assert!(!private_root.join("codex-team").exists());
        assert!(private_root.join("codex-local-main/config.toml").is_file());
    }

    #[test]
    fn profiles_and_detection_shims_seed_private_homes_without_clobbering_existing_config() {
        let profiles =
            build_active_profiles(Some(&crate::profiles_config::ProfileTable::from([(
                "codex-local-deep".to_owned(),
                ClaudeProfile::new(true),
            )])));
        let homes = codex_profile_homes_for(PathBuf::from("/data").as_path(), &profiles).unwrap();
        assert_eq!(
            homes.get("codex-local-deep"),
            Some(&PathBuf::from("/data/codex-homes/codex-local-deep"))
        );
        assert!(!homes.contains_key("codex-local-long"));
        assert!(!homes.contains_key("codex-official"));
        assert_eq!(
            codex_home_for_profile(
                PathBuf::from("/data").as_path(),
                "codex-local-main",
                &profiles
            )
            .unwrap(),
            Some(PathBuf::from("/data/codex-homes/codex-local-main"))
        );
        assert_eq!(
            codex_home_for_profile(
                PathBuf::from("/data").as_path(),
                "codex-official",
                &profiles
            )
            .unwrap(),
            None
        );
        assert!(
            private_codex_home_profiles_for(&profiles)
                .unwrap()
                .contains(&"codex-local-deep".to_owned())
        );

        let (temp, _) = generated(&profiles);
        let target = temp.path().join("codex-homes/codex-local-deep/config.toml");
        let original = fs::read_to_string(&target).unwrap();
        for key in ["approval_policy", "sandbox_mode", "preferred_auth_method"] {
            assert!(original.contains(key));
        }
        fs::write(
            &target,
            format!("{original}\n[projects.'d:\\Coterm']\ntrust_level = \"trusted\"\n"),
        )
        .unwrap();
        ensure_agent_shims(
            temp.path(),
            "http://127.0.0.1:8787",
            &profiles,
            &AgentShimPaths::default(),
        )
        .unwrap();
        let after = fs::read_to_string(&target).unwrap();
        assert!(after.contains("trust_level = \"trusted\""));
        assert_eq!(after.matches("approval_policy =").count(), 1);
    }

    #[test]
    fn profiles_and_detection_powershell_shims_match_model_env_and_provider_contract() {
        let profiles = default_profiles();
        let (_temp, dir) = generated(&profiles);
        let main = fs::read_to_string(dir.join("claude-local-main.ps1")).unwrap();
        for needle in [
            "$env:ANTHROPIC_BASE_URL='http://127.0.0.1:8787'",
            "$env:ANTHROPIC_MODEL='my-glm-flash'",
            "$env:CLAUDE_CODE_MAX_CONTEXT_TOKENS='200000'",
            "$env:CLAUDE_CODE_AUTO_COMPACT_WINDOW='200000'",
            "$env:CLAUDE_AUTOCOMPACT_PCT_OVERRIDE='85'",
            "claude @cmdArgs",
        ] {
            assert!(main.contains(needle), "missing {needle}");
        }
        let long2 = fs::read_to_string(dir.join("codex-local-long2.ps1")).unwrap();
        for needle in [
            "$env:MYQWEN_API_KEY=",
            "model_provider=\"myqwen\"",
            "model=\"my-qwen\"",
            "model_context_window=190000",
            "model_auto_compact_token_limit=170000",
            "model_auto_compact_token_limit_scope=\"total\"",
            "check_for_update_on_startup=false",
            "codex @cmdArgs",
        ] {
            assert!(long2.contains(needle), "missing {needle}");
        }
        let official = fs::read_to_string(dir.join("claude-official.ps1")).unwrap();
        assert!(official.contains("$env:ANTHROPIC_BASE_URL=$null"));
        assert!(official.contains("if ($Model)"));
        let codex_official = fs::read_to_string(dir.join("codex-official.ps1")).unwrap();
        assert!(codex_official.contains("$env:CODEX_HOME=$null"));
        assert!(codex_official.contains("resume $Resume"));
        let gemini = fs::read_to_string(dir.join("gemini.ps1")).unwrap();
        assert!(gemini.contains("GEMINI_API_KEY"));
        assert!(gemini.contains("gemini --yolo"));
        let team = fs::read_to_string(dir.join("codex-team.ps1")).unwrap();
        assert!(team.contains("'--profile', 'codex-team'"));
        assert!(!team.contains("TEAM_API_KEY"));
        assert!(!team.contains("model_provider"));
        let default_agy = fs::read_to_string(dir.join("agy.ps1")).unwrap();
        assert!(default_agy.contains("$cmdArgs = @('--dangerously-skip-permissions')"));
        assert!(default_agy.contains("& $agy @cmdArgs"));
        assert!(!default_agy.contains("--model"));
        let agy = fs::read_to_string(dir.join("agy-claude-opus.ps1")).unwrap();
        assert!(agy.contains("Join-Path $env:LOCALAPPDATA 'agy\\bin\\agy.exe'"));
        assert!(
            agy.contains("'--model', 'claude-opus-5-5-high', '--dangerously-skip-permissions'")
        );
        assert!(agy.contains("@('--conversation', $Resume)"));
        assert!(!agy.contains("ANTHROPIC_"));
    }

    #[test]
    fn profiles_and_detection_posix_shims_preserve_task_session_and_quoted_values() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("model'quoted".to_owned());
        custom.base_url = Some("http://127.0.0.1:9000/'route".to_owned());
        custom.auth_token = Some("tok'en".to_owned());
        let profiles =
            build_active_profiles(Some(&crate::profiles_config::ProfileTable::from([(
                "claude-hot".to_owned(),
                custom,
            )])));
        let (_temp, dir) = generated(&profiles);
        let claude = fs::read_to_string(dir.join("claude-hot")).unwrap();
        assert!(claude.contains("export ANTHROPIC_AUTH_TOKEN='tok'\\''en'"));
        assert!(claude.contains("export ANTHROPIC_BASE_URL='http://127.0.0.1:9000/'\\''route'"));
        assert!(claude.contains("--model 'model'\\''quoted'"));
        assert!(claude.contains("cmd_args+=(--resume \"$resume\")"));
        assert!(claude.contains("cmd_args+=(-p \"$task\")"));
        assert!(claude.contains("claude \"${cmd_args[@]}\""));
        let codex = fs::read_to_string(dir.join("codex-local-main")).unwrap();
        assert!(codex.contains("export CODEX_HOME="));
        assert!(codex.contains("export GLM_API_KEY="));
        assert!(codex.contains("model_provider=\"glm\""));
        assert!(codex.contains("check_for_update_on_startup=false"));
        assert!(codex.contains("exec --skip-git-repo-check --cd \"$PWD\" \"$task\""));
        let official = fs::read_to_string(dir.join("claude-official")).unwrap();
        assert!(official.contains("unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN"));
        assert!(!official.contains("$env:"));
        let default_agy = fs::read_to_string(dir.join("agy")).unwrap();
        assert!(default_agy.contains("cmd_args=(--dangerously-skip-permissions)"));
        assert!(default_agy.contains("\"$agy\" \"${cmd_args[@]}\""));
        assert!(!default_agy.contains("cmd_args=(--model"));
        let agy = fs::read_to_string(dir.join("agy-gemini-neon")).unwrap();
        assert!(
            agy.contains("cmd_args=(--model 'gemini-4-neon-high' --dangerously-skip-permissions)")
        );
        assert!(agy.contains("cmd_args+=(--conversation \"$resume\")"));
        assert!(agy.contains("\"$agy\" \"${cmd_args[@]}\""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn profiles_and_detection_posix_agy_shim_skips_itself_and_executes_real_path_cli() {
        use std::{
            os::unix::fs::{PermissionsExt, symlink},
            process::Command,
        };

        let profiles = default_profiles();
        let (temp, launchers) = generated(&profiles);
        let real_bin = temp.path().join("real bin");
        fs::create_dir(&real_bin).unwrap();
        let real_agy = real_bin.join("agy");
        fs::write(
            &real_agy,
            concat!(
                "#!/usr/bin/env bash\n",
                "printf 'real-agy\\n' > \"$COTERM_TEST_AGENT_LOG\"\n",
                "printf '<%s>\\n' \"$@\" >> \"$COTERM_TEST_AGENT_LOG\"\n",
            ),
        )
        .unwrap();
        fs::set_permissions(&real_agy, fs::Permissions::from_mode(0o755)).unwrap();
        let launcher_alias = temp.path().join("launcher-alias");
        symlink(&launchers, &launcher_alias).unwrap();
        let log = temp.path().join("agy.log");
        let output = Command::new("/usr/bin/timeout")
            .arg("10")
            .arg(launchers.join("agy-gemini-neon"))
            .args([
                "--resume",
                "conversation-123",
                "--task",
                "task with 'quotes' and $(literal)",
            ])
            .env(
                "PATH",
                format!(
                    "{}:{}:{}:/usr/bin:/bin",
                    launchers.display(),
                    launcher_alias.display(),
                    real_bin.display()
                ),
            )
            .env("HOME", temp.path().join("home-without-agy"))
            .env("COTERM_TEST_AGENT_LOG", &log)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "recursive or invalid shim: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            concat!(
                "real-agy\n",
                "<--model>\n",
                "<gemini-4-neon-high>\n",
                "<--dangerously-skip-permissions>\n",
                "<--conversation>\n",
                "<conversation-123>\n",
                "<-p>\n",
                "<task with 'quotes' and $(literal)>\n",
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn profiles_and_detection_posix_agy_shim_falls_back_to_home_local_bin() {
        use std::{os::unix::fs::PermissionsExt, process::Command};

        let profiles = default_profiles();
        let (temp, launchers) = generated(&profiles);
        let home = temp.path().join("home");
        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let fallback_agy = local_bin.join("agy");
        fs::write(
            &fallback_agy,
            "#!/usr/bin/env bash\nprintf '<%s>\\n' \"$@\" > \"$COTERM_TEST_AGENT_LOG\"\n",
        )
        .unwrap();
        fs::set_permissions(&fallback_agy, fs::Permissions::from_mode(0o755)).unwrap();
        let log = temp.path().join("agy-fallback.log");
        let output = Command::new("/usr/bin/timeout")
            .arg("10")
            .arg(launchers.join("agy"))
            .args(["--resume", "conversation-456", "--task", "fallback task"])
            .env("PATH", format!("{}:/usr/bin:/bin", launchers.display()))
            .env("HOME", &home)
            .env("COTERM_TEST_AGENT_LOG", &log)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fallback did not execute: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            concat!(
                "<--dangerously-skip-permissions>\n",
                "<--conversation>\n",
                "<conversation-456>\n",
                "<-p>\n",
                "<fallback task>\n",
            )
        );
    }

    #[test]
    fn profiles_and_detection_shim_commands_use_native_dialects_and_quote_data() {
        let dir = if cfg!(windows) {
            PathBuf::from(r"C:\Coterm\agent's")
        } else {
            PathBuf::from("/tmp/Coterm/agent's")
        };
        let ps = shim_command(
            "claude-local-main",
            &dir,
            Some("session'id"),
            Some("task $(literal)"),
            LaunchDialect::PowerShell,
        );
        assert!(ps.starts_with("& '"));
        assert!(ps.contains("claude-local-main.ps1'"));
        assert!(ps.contains("-Resume 'session''id'"));
        assert!(ps.contains("-Task 'task $(literal)'"));
        let posix = shim_command(
            "codex-local-main",
            &dir,
            Some("session'id"),
            Some("task $(literal)"),
            LaunchDialect::Posix,
        );
        assert!(posix.contains(&format!("{}codex-local-main'", std::path::MAIN_SEPARATOR)));
        assert!(posix.contains("--resume 'session'\\''id'"));
        assert!(posix.contains("--task 'task $(literal)'"));
        assert!(!posix.contains(".ps1"));
        assert!(!posix.contains("$env:"));
    }

    #[cfg(unix)]
    #[test]
    fn profiles_and_detection_generated_posix_scripts_pass_bash_parser() {
        let profiles = default_profiles();
        let (_temp, dir) = generated(&profiles);
        for profile in all_shim_profiles_for(&profiles) {
            let output = std::process::Command::new("bash")
                .arg("-n")
                .arg(dir.join(&profile))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{profile}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    struct FakeUserPath {
        value: Mutex<String>,
        reads: AtomicUsize,
        writes: Mutex<Vec<String>>,
    }

    impl WindowsUserPathStore for FakeUserPath {
        fn read_user_path(&self) -> std::io::Result<String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.lock().unwrap().clone())
        }

        fn write_user_path(&self, path: &str) -> std::io::Result<()> {
            *self.value.lock().unwrap() = path.to_owned();
            self.writes.lock().unwrap().push(path.to_owned());
            Ok(())
        }
    }

    #[test]
    fn windows_launchers_are_first_for_every_spawn_and_stable_registry_write() {
        let launcher = r"C:\Users\alice\AppData\Roaming\Coterm\agent-launchers";
        let legacy = r"C:\Users\alice\AppData\Roaming\Coterm\agent-launchers";
        let temp_root = r"C:\Users\alice\AppData\Local\Temp";
        let inherited = format!(
            r"{legacy};{launcher};C:\Windows\System32;{temp_root}\coterm-action-one\agent-launchers"
        );
        assert_eq!(
            compose_windows_child_path(launcher, &inherited, temp_root),
            format!(r"{launcher};{legacy};C:\Windows\System32")
        );

        let store = FakeUserPath {
            value: Mutex::new(format!(
                r"C:\projects\wt\userdata-test\agent-launchers;{legacy};C:\Windows\System32;{launcher};E:\missing\agent-launchers;D:\unrelated-missing-tool"
            )),
            reads: AtomicUsize::new(0),
            writes: Mutex::new(Vec::new()),
        };
        persist_agent_launcher_dir_with_registry(
            true,
            std::path::Path::new(launcher),
            &store,
            |entry| {
                assert!(
                    !entry.contains("Coterm"),
                    "legacy Coterm must not be probed for deletion"
                );
                entry == launcher
            },
        )
        .unwrap();
        let expected =
            format!(r"{launcher};{legacy};C:\Windows\System32;D:\unrelated-missing-tool");
        assert_eq!(store.value.lock().unwrap().as_str(), expected);
        assert_eq!(
            store.writes.lock().unwrap().as_slice(),
            std::slice::from_ref(&expected)
        );

        // Reordering is idempotent; an already-correct User PATH is not rewritten.
        persist_agent_launcher_dir_with_registry(
            true,
            std::path::Path::new(launcher),
            &store,
            |_| false,
        )
        .unwrap();
        assert_eq!(store.reads.load(Ordering::SeqCst), 2);
        assert_eq!(store.writes.lock().unwrap().len(), 1);
    }

    #[test]
    fn windows_launcher_registry_is_untouched_for_non_stable_instances() {
        let beta = r"C:\Users\alice\AppData\Roaming\Coterm Beta\agent-launchers";
        let store = FakeUserPath {
            value: Mutex::new(r"C:\Windows\System32".to_owned()),
            reads: AtomicUsize::new(0),
            writes: Mutex::new(Vec::new()),
        };
        persist_agent_launcher_dir_with_registry(false, std::path::Path::new(beta), &store, |_| {
            panic!("a non-stable instance must not probe the persistent PATH")
        })
        .unwrap();
        assert_eq!(store.reads.load(Ordering::SeqCst), 0);
        assert!(store.writes.lock().unwrap().is_empty());
        assert_eq!(store.value.lock().unwrap().as_str(), r"C:\Windows\System32");
    }

    #[test]
    fn agent_setup_codex_team_bootstrap_is_skipped_without_template_dir() {
        let profiles = default_profiles();
        let (temp, _) = generated(&profiles);
        assert!(!temp.path().join("codex-homes/codex-team").exists());
        // Default paths carry no bootstrap config.
        assert!(AgentShimPaths::default().codex_team.is_none());
    }

    #[test]
    fn agent_setup_codex_team_bootstrap_writes_official_home_config() {
        let profiles = default_profiles();
        let template_dir = TempDir::new().unwrap();
        std::fs::write(
            template_dir
                .path()
                .join(crate::codex_team_setup::CODEX_TEAM_TEMPLATE_NAME),
            concat!(
                "# coterm-managed: codex-team v1\n",
                "model = \"gpt-6.1-sol\"\n",
                "model_provider = \"openai\"\n\n",
                "[model_providers.team_free]\n",
                "base_url = \"__PROXY__/v1\"\n\n",
                "[mcp_servers.codex_team]\n",
                "command = \"__NODE__\"\n",
                "args = [\"__BRIDGE__\"]\n",
            ),
        )
        .unwrap();
        let codex_dir = TempDir::new().unwrap();
        let mut team = CodexTeamShimOptions::new(template_dir.path());
        team.exec_path = Some(PathBuf::from("C:/node/node.exe"));
        team.codex_dir = Some(codex_dir.path().to_path_buf());
        let paths = AgentShimPaths {
            codex_team: Some(team),
            ..AgentShimPaths::default()
        };
        let temp = TempDir::new().unwrap();
        ensure_agent_shims(temp.path(), "http://127.0.0.1:8787", &profiles, &paths).unwrap();
        let written = std::fs::read_to_string(
            codex_dir
                .path()
                .join(crate::codex_team_setup::CODEX_TEAM_CONFIG_NAME),
        )
        .unwrap();
        assert!(written.starts_with(crate::codex_team_setup::CODEX_TEAM_MARKER));
        assert!(written.contains("base_url = \"http://127.0.0.1:8787/v1\""));
        assert!(written.contains("C:/node/node.exe"));
    }

    #[test]
    fn profiles_and_detection_temp_path_pruning_retains_non_test_entries() {
        let root = r"C:\Users\alice\AppData\Local\Temp";
        let entries = [
            r"C:\Windows\System32",
            &format!(r"{root}\coterm-action-vy2ybg\agent-launchers"),
            &format!(r"{root}\ai-terminal-packaged-e2e-7te8LU\agent-launchers"),
            r"C:\Users\alice\AppData\Roaming\Coterm\agent-launchers",
            &format!(r"{root}\other-tool-cache"),
        ];
        assert_eq!(
            prune_temp_launcher_entries(&entries, root),
            vec![
                r"C:\Windows\System32".to_owned(),
                r"C:\Users\alice\AppData\Roaming\Coterm\agent-launchers".to_owned(),
                format!(r"{root}\other-tool-cache"),
            ]
        );
    }
}
