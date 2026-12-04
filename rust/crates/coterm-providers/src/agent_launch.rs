//! Trusted commands for the fixed AgentApi Claude implementer.
//!
//! Prompts, paths, session IDs, proxy URLs, and tokens are quoted data. This
//! builder deliberately does not reuse the generic interactive launcher's
//! permission overrides or profile context injection.

use std::path::Path;

use async_trait::async_trait;
use coterm_core::{AgentApiImplementerCommandInput, AgentApiImplementerCommands};

use crate::{
    agent_shims::{
        AgentShimPaths, agy_model, all_shim_profiles_for, posix_agy_lookup, powershell_agy_lookup,
        shim_command,
    },
    codex_profiles::{
        CodexHome, codex_provider_config_values, resolve_codex_auth_token, resolve_codex_base_url,
        resolve_codex_profile_spec,
    },
    profiles_config::{
        DEFAULT_AUTH_TOKEN, DEFAULT_PROXY_URL, MYGLM_MODEL, MYQWEN_MODEL, ProfileTable,
        build_profile_env, default_profiles,
    },
};

const LOCAL_GLM_MODEL: &str = "my-glm-flash";
const STABLE_SESSION_ERROR: &str = "AgentApi implementer requires a stable UUID session ID.";

/// Provider-owned implementation of the workflow command port. Executable and
/// capability discovery beyond this checked `claude` launch remains in P6.1.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeAgentApiImplementerCommands;

#[async_trait]
impl AgentApiImplementerCommands for ClaudeAgentApiImplementerCommands {
    async fn implementer_command(
        &self,
        input: AgentApiImplementerCommandInput,
    ) -> Result<String, String> {
        build_agent_api_implementer_command(&input)
    }
}

/// Build a checked CLI command for the host platform. Fresh turns pin a new
/// stable session; corrections resume that exact session.
pub fn build_agent_api_implementer_command(
    input: &AgentApiImplementerCommandInput,
) -> Result<String, String> {
    build_agent_api_implementer_command_for_dialect(input, LaunchDialect::platform())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchDialect {
    PowerShell,
    Posix,
}

impl LaunchDialect {
    pub const fn platform() -> Self {
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Posix
        }
    }
}

fn build_agent_api_implementer_command_for_dialect(
    input: &AgentApiImplementerCommandInput,
    dialect: LaunchDialect,
) -> Result<String, String> {
    if !valid_session_id(&input.session_id) {
        return Err(STABLE_SESSION_ERROR.to_owned());
    }

    let session_flag = if input.resume {
        "--resume"
    } else {
        "--session-id"
    };
    let cli = format!(
        "claude --model {model} {session_flag} {session} -p {prompt} --teammate-mode in-process",
        model = quote(LOCAL_GLM_MODEL, dialect),
        session = quote(&input.session_id, dialect),
        prompt = quote(&input.prompt, dialect),
    );
    let body = command_in_worktree(input, &cli, dialect);
    Ok(checked_claude_command(&body, dialect))
}

fn command_in_worktree(
    input: &AgentApiImplementerCommandInput,
    cli: &str,
    dialect: LaunchDialect,
) -> String {
    let path = quote(&input.cwd, dialect);
    let environment = [
        ("ANTHROPIC_BASE_URL", input.proxy_url.as_str()),
        ("ANTHROPIC_AUTH_TOKEN", input.auth_token.as_str()),
        ("ANTHROPIC_MODEL", LOCAL_GLM_MODEL),
        ("ANTHROPIC_SMALL_FAST_MODEL", "claude-3-5-haiku-latest"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_COST_WARNINGS", "1"),
        ("CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS", "1"),
        ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"),
        ("CLAUDE_CODE_ATTRIBUTION_HEADER", "0"),
        ("CLAUDE_CODE_WORKFLOWS", "1"),
        ("DISABLE_GROWTHBOOK", "1"),
    ];
    match dialect {
        LaunchDialect::PowerShell => {
            let mut statements = Vec::with_capacity(environment.len() + 2);
            statements.push(format!("Set-Location -LiteralPath {path}"));
            statements.extend(
                environment
                    .into_iter()
                    .map(|(key, value)| format!("$env:{key}={}", quote(value, dialect))),
            );
            statements.push(cli.to_owned());
            statements.join("; ")
        }
        LaunchDialect::Posix => {
            let mut statements = Vec::with_capacity(environment.len() + 2);
            statements.push(format!("cd -- {path}"));
            statements.extend(
                environment
                    .into_iter()
                    .map(|(key, value)| format!("export {key}={}", quote(value, dialect))),
            );
            statements.push(cli.to_owned());
            statements.join(" && ")
        }
    }
}

fn checked_claude_command(command: &str, dialect: LaunchDialect) -> String {
    let message = "找不到 claude CLI（Claude Code），請先安裝：npm i -g @anthropic-ai/claude-code，裝好後重開終端再試。";
    match dialect {
        LaunchDialect::PowerShell => format!(
            "if (!(Get-Command 'claude' -ErrorAction SilentlyContinue)) {{ Write-Host {} -ForegroundColor Yellow }} else {{ {command} }}",
            quote(message, dialect)
        ),
        LaunchDialect::Posix => format!(
            "if ! command -v claude >/dev/null 2>&1; then printf '%s\\n' {}; else {command}; fi",
            quote(message, dialect)
        ),
    }
}

pub(crate) fn quote(value: &str, dialect: LaunchDialect) -> String {
    match dialect {
        LaunchDialect::PowerShell => format!("'{}'", value.replace('\'', "''")),
        LaunchDialect::Posix => format!("'{}'", value.replace('\'', "'\\''")),
    }
}

fn valid_session_id(value: &str) -> bool {
    value.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| value.as_bytes()[index] == b'-')
        && matches!(value.as_bytes()[14], b'1'..=b'5')
        && matches!(
            value.as_bytes()[19],
            b'8' | b'9' | b'a' | b'b' | b'A' | b'B'
        )
        && value
            .bytes()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

/// Build the generic shell-ready AgentApi launch from the active profile table.
/// The renderer/API never supplies executable names, flags, or environment.
pub fn build_agent_launch_command(
    agent_profile: &str,
    cwd: &str,
    task: Option<&str>,
    resume_session_id: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    launcher_dir: Option<&Path>,
) -> Result<Option<String>, String> {
    build_agent_launch_command_for_dialect(
        agent_profile,
        cwd,
        task,
        resume_session_id,
        profiles,
        proxy_url,
        launcher_dir,
        &AgentShimPaths::from_process(),
        LaunchDialect::platform(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_agent_launch_command_for_dialect(
    agent_profile: &str,
    cwd: &str,
    task: Option<&str>,
    resume_session_id: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    launcher_dir: Option<&Path>,
    paths: &AgentShimPaths,
    dialect: LaunchDialect,
) -> Result<Option<String>, String> {
    if !crate::agent_shims::supported_agent_profiles_for(profiles)
        .iter()
        .any(|profile| profile == agent_profile)
    {
        return Ok(None);
    }
    let location = match dialect {
        LaunchDialect::PowerShell => {
            format!("Set-Location -LiteralPath {}", quote(cwd, dialect))
        }
        LaunchDialect::Posix => format!("cd -- {}", quote(cwd, dialect)),
    };
    if let Some(directory) = launcher_dir {
        let launch = shim_command(agent_profile, directory, resume_session_id, task, dialect);
        return Ok(Some(match dialect {
            LaunchDialect::PowerShell => format!("{location}; {launch}"),
            LaunchDialect::Posix => format!("{location} && {launch}"),
        }));
    }

    let mut statements = Vec::new();
    if dialect == LaunchDialect::PowerShell
        && let Some(proxy_dir) = &paths.proxy_dir
    {
        let watchdog = proxy_dir.join("llm-proxy").join("proxy_watchdog.py");
        statements.push(format!(
            "$proxyDir={}",
            quote(&proxy_dir.to_string_lossy(), dialect)
        ));
        statements.push(format!(
            "if (-not (netstat -an | Select-String ':8787 .*LISTENING')) {{ Start-Process -WindowStyle Hidden -FilePath 'cmd.exe' -ArgumentList '/c', 'python \"{}\"'; Start-Sleep -Seconds 3 }}",
            watchdog.to_string_lossy().replace('\'', "''")
        ));
    }
    statements.push(location);
    let executable = if agent_profile.starts_with("codex-") {
        "codex"
    } else {
        "claude"
    };
    if executable == "codex" {
        statements.extend(codex_launch_statements(
            agent_profile,
            cwd,
            task,
            resume_session_id,
            profiles,
            proxy_url,
            paths,
            dialect,
        )?);
    } else {
        statements.extend(claude_launch_statements(
            agent_profile,
            task,
            resume_session_id,
            profiles,
            proxy_url,
            dialect,
        ));
    }
    let separator = match dialect {
        LaunchDialect::PowerShell => "; ",
        LaunchDialect::Posix => " && ",
    };
    Ok(Some(checked_provider_command(
        executable,
        &statements.join(separator),
        dialect,
    )))
}

#[allow(clippy::too_many_arguments)]
fn codex_launch_statements(
    profile: &str,
    cwd: &str,
    task: Option<&str>,
    resume: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    paths: &AgentShimPaths,
    dialect: LaunchDialect,
) -> Result<Vec<String>, String> {
    let spec = resolve_codex_profile_spec(profile, Some(profiles))?;
    let config_args = spec
        .as_ref()
        .filter(|spec| spec.home == CodexHome::Private)
        .map(|spec| {
            codex_provider_config_values(
                spec,
                &resolve_codex_base_url(profile, proxy_url, Some(profiles)),
            )
            .into_iter()
            .flat_map(|value| ["-c".to_owned(), quote(&value, dialect)])
            .collect::<Vec<_>>()
            .join(" ")
        })
        .unwrap_or_default();
    let mut cli = format!("codex --dangerously-bypass-approvals-and-sandbox {config_args}");
    if let Some(session) = resume {
        cli.push_str(&format!(" resume {}", quote(session, dialect)));
        if let Some(task) = task {
            cli.push_str(&format!(" {}", quote(task, dialect)));
        }
    } else if let Some(task) = task {
        cli.push_str(&format!(
            " exec --skip-git-repo-check --cd {} {}",
            quote(cwd, dialect),
            quote(task, dialect)
        ));
    }
    let qwen = profile == "codex-local-long";
    let home = paths.private_codex_home_override(profile).or_else(|| {
        if qwen {
            paths.codex_long_home.clone().or_else(|| {
                paths
                    .proxy_dir
                    .as_ref()
                    .map(|directory| directory.join("codex_long"))
            })
        } else {
            paths.codex_home.clone()
        }
    });
    let mut statements = Vec::new();
    if let Some(home) = home {
        statements.push(environment_statement(
            "CODEX_HOME",
            &home.to_string_lossy(),
            dialect,
        ));
    }
    if let Some(spec) = spec.as_ref().filter(|spec| spec.home == CodexHome::Private) {
        let key = spec.launcher_env_key.as_deref().unwrap_or(&spec.env_key);
        let token =
            resolve_codex_auth_token(profile, Some(spec), Some(profiles), DEFAULT_AUTH_TOKEN);
        statements.push(environment_statement(key, &token, dialect));
    } else {
        statements.push(environment_statement(
            if qwen { "QWEN_API_KEY" } else { "GLM_API_KEY" },
            DEFAULT_AUTH_TOKEN,
            dialect,
        ));
    }
    statements.push(cli.trim().to_owned());
    Ok(statements)
}

fn claude_launch_statements(
    profile: &str,
    task: Option<&str>,
    resume: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    dialect: LaunchDialect,
) -> Vec<String> {
    let model = profiles
        .get(profile)
        .and_then(|profile| profile.model.clone())
        .unwrap_or_else(|| {
            match profile {
                "claude-local-main" => MYGLM_MODEL,
                "claude-local-long2" => MYQWEN_MODEL,
                "claude-local-freeform" => "claude-haiku-4-5-20251001",
                _ => "claude-3-5-sonnet-latest",
            }
            .to_owned()
        });
    let mut arguments = vec![
        "claude".to_owned(),
        "--model".to_owned(),
        quote(&model, dialect),
    ];
    if let Some(session) = resume {
        arguments.extend(["--resume".to_owned(), quote(session, dialect)]);
    }
    if let Some(task) = task {
        arguments.extend(["-p".to_owned(), quote(task, dialect)]);
    }
    arguments.extend([
        "--dangerously-skip-permissions".to_owned(),
        "--teammate-mode".to_owned(),
        "in-process".to_owned(),
    ]);

    let defaults = default_profiles();
    let custom = profiles.contains_key(profile) && !defaults.contains_key(profile);
    let mut environment = if custom {
        let mut env = build_profile_env(profile, proxy_url, Some(profiles), None);
        env.insert(
            "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS".to_owned(),
            "1".to_owned(),
        );
        env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "1".to_owned());
        env
    } else {
        let entry = profiles.get(profile);
        let base_url = entry
            .and_then(|entry| entry.env.get("ANTHROPIC_BASE_URL"))
            .and_then(Clone::clone)
            .or_else(|| entry.and_then(|entry| entry.base_url.clone()))
            .unwrap_or_else(|| proxy_url.to_owned());
        let token = entry
            .and_then(|entry| entry.env.get("ANTHROPIC_AUTH_TOKEN"))
            .and_then(Clone::clone)
            .or_else(|| entry.and_then(|entry| entry.auth_token.clone()))
            .unwrap_or_else(|| DEFAULT_AUTH_TOKEN.to_owned());
        let mut env = std::collections::BTreeMap::from([
            ("ANTHROPIC_BASE_URL".to_owned(), base_url),
            ("ANTHROPIC_AUTH_TOKEN".to_owned(), token),
            ("ANTHROPIC_MODEL".to_owned(), model.clone()),
            (
                "ANTHROPIC_SMALL_FAST_MODEL".to_owned(),
                "claude-3-5-haiku-latest".to_owned(),
            ),
            ("DISABLE_TELEMETRY".to_owned(), "1".to_owned()),
            ("DISABLE_COST_WARNINGS".to_owned(), "1".to_owned()),
            (
                "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS".to_owned(),
                "1".to_owned(),
            ),
            ("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "1".to_owned()),
            ("CLAUDE_CODE_ATTRIBUTION_HEADER".to_owned(), "0".to_owned()),
            ("CLAUDE_CODE_WORKFLOWS".to_owned(), "1".to_owned()),
            ("DISABLE_GROWTHBOOK".to_owned(), "1".to_owned()),
        ]);
        if let Some(values) = match profile {
            "claude-local-main" => Some((200_000, 200_000, 85)),
            "claude-local-long2" => Some((255_000, 255_000, 85)),
            _ => None,
        } {
            env.extend([
                (
                    "CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP".to_owned(),
                    "1".to_owned(),
                ),
                (
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_owned(),
                    values.0.to_string(),
                ),
                (
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_owned(),
                    values.1.to_string(),
                ),
                (
                    "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".to_owned(),
                    values.2.to_string(),
                ),
            ]);
        }
        env
    };
    // Keep output deterministic even when a custom map used a different source order.
    let environment = std::mem::take(&mut environment)
        .into_iter()
        .map(|(key, value)| environment_statement(&key, &value, dialect));
    environment
        .chain(std::iter::once(arguments.join(" ")))
        .collect()
}

fn environment_statement(key: &str, value: &str, dialect: LaunchDialect) -> String {
    match dialect {
        LaunchDialect::PowerShell => format!("$env:{key}={}", quote(value, dialect)),
        LaunchDialect::Posix => format!("export {key}={}", quote(value, dialect)),
    }
}

fn checked_provider_command(executable: &str, body: &str, dialect: LaunchDialect) -> String {
    let (family, package) = if executable == "codex" {
        ("Codex", "@openai/codex")
    } else {
        ("Claude Code", "@anthropic-ai/claude-code")
    };
    let message = format!(
        "找不到 {executable} CLI（{family}），請先安裝：npm i -g {package}，裝好後重開終端再試。"
    );
    match dialect {
        LaunchDialect::PowerShell => format!(
            "if (!(Get-Command '{}' -ErrorAction SilentlyContinue)) {{ Write-Host {} -ForegroundColor Yellow }} else {{ {body} }}",
            executable.replace('\'', "''"),
            quote(&message, dialect)
        ),
        LaunchDialect::Posix => format!(
            "if ! command -v {executable} >/dev/null 2>&1; then printf '%s\\n' {}; else {body}; fi",
            quote(&message, dialect)
        ),
    }
}

/// Rebuild a restored user-launched agent from persisted identity, never from
/// a persisted shell command. Unlike the AgentApi allowlist this includes
/// paid/official profiles, but only host-generated shims or fixed CLI fallbacks.
#[allow(clippy::too_many_arguments)]
pub fn build_session_resume_command(
    agent_profile: &str,
    cwd: &str,
    session_id: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    launcher_dir: Option<&Path>,
) -> Result<Option<String>, String> {
    build_session_resume_command_for_dialect(
        agent_profile,
        cwd,
        session_id,
        profiles,
        proxy_url,
        launcher_dir,
        &AgentShimPaths::from_process(),
        LaunchDialect::platform(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_session_resume_command_for_dialect(
    agent_profile: &str,
    cwd: &str,
    session_id: Option<&str>,
    profiles: &ProfileTable,
    proxy_url: &str,
    launcher_dir: Option<&Path>,
    paths: &AgentShimPaths,
    dialect: LaunchDialect,
) -> Result<Option<String>, String> {
    if agent_profile == "council" {
        return Ok(None);
    }
    let safe_session = session_id.filter(|session| {
        (1..=200).contains(&session.len())
            && session
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    });
    if crate::agent_shims::supported_agent_profiles_for(profiles)
        .iter()
        .any(|profile| profile == agent_profile)
    {
        return build_agent_launch_command_for_dialect(
            agent_profile,
            cwd,
            None,
            safe_session,
            profiles,
            proxy_url,
            launcher_dir,
            paths,
            dialect,
        );
    }
    if let Some(directory) = launcher_dir
        && all_shim_profiles_for(profiles)
            .iter()
            .any(|profile| profile == agent_profile)
    {
        // Gemini resumes by its own index, not a stored provider session id.
        let resume = safe_session.filter(|_| agent_profile != "gemini");
        let location = match dialect {
            LaunchDialect::PowerShell => {
                format!("Set-Location -LiteralPath {}", quote(cwd, dialect))
            }
            LaunchDialect::Posix => format!("cd -- {}", quote(cwd, dialect)),
        };
        let launch = shim_command(agent_profile, directory, resume, None, dialect);
        return Ok(Some(match dialect {
            LaunchDialect::PowerShell => format!("{location}; {launch}"),
            LaunchDialect::Posix => format!("{location} && {launch}"),
        }));
    }

    let location = match dialect {
        LaunchDialect::PowerShell => {
            format!("Set-Location -LiteralPath {}", quote(cwd, dialect))
        }
        LaunchDialect::Posix => format!("cd -- {}", quote(cwd, dialect)),
    };
    if let Some(model) = agy_model(agent_profile) {
        let model = model
            .map(|model| format!(" --model {}", quote(model, dialect)))
            .unwrap_or_default();
        let conversation = safe_session
            .map(|session| format!(" --conversation {}", quote(session, dialect)))
            .unwrap_or_default();
        let mut statements = vec![location];
        statements.extend(match dialect {
            LaunchDialect::PowerShell => powershell_agy_lookup(),
            LaunchDialect::Posix => posix_agy_lookup(),
        });
        statements.push(match dialect {
            LaunchDialect::PowerShell => {
                format!("& $agy{model} --dangerously-skip-permissions{conversation}")
            }
            LaunchDialect::Posix => {
                format!("\"$agy\"{model} --dangerously-skip-permissions{conversation}")
            }
        });
        let separator = match dialect {
            LaunchDialect::PowerShell => "; ",
            LaunchDialect::Posix => " && ",
        };
        return Ok(Some(statements.join(separator)));
    }
    if agent_profile == "claude-official" {
        let resume = safe_session
            .map(|session| format!(" --resume {}", quote(session, dialect)))
            .unwrap_or_default();
        let body = match dialect {
            LaunchDialect::PowerShell => [
                location,
                "$env:ANTHROPIC_BASE_URL=$null; $env:ANTHROPIC_AUTH_TOKEN=$null; $env:ANTHROPIC_MODEL=$null; $env:ANTHROPIC_SMALL_FAST_MODEL=$null".to_owned(),
                "$env:CLAUDE_CODE_WORKFLOWS='1'".to_owned(),
                "$env:CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS='1'".to_owned(),
                "$env:CLAUDE_CODE_DISABLE_AGENT_VIEW='1'".to_owned(),
                format!("claude{resume} --dangerously-skip-permissions --teammate-mode in-process"),
            ]
            .join("; "),
            LaunchDialect::Posix => [
                location,
                "unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN ANTHROPIC_MODEL ANTHROPIC_SMALL_FAST_MODEL".to_owned(),
                "export CLAUDE_CODE_WORKFLOWS='1'".to_owned(),
                "export CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS='1'".to_owned(),
                "export CLAUDE_CODE_DISABLE_AGENT_VIEW='1'".to_owned(),
                format!("claude{resume} --dangerously-skip-permissions --teammate-mode in-process"),
            ]
            .join(" && "),
        };
        return Ok(Some(checked_provider_command("claude", &body, dialect)));
    }
    if agent_profile == "codex-official" {
        let resume = safe_session
            .map(|session| format!(" resume {}", quote(session, dialect)))
            .unwrap_or_default();
        let body = match dialect {
            LaunchDialect::PowerShell => format!(
                "{location}; $env:CODEX_HOME=$null; codex --dangerously-bypass-approvals-and-sandbox{resume}"
            ),
            LaunchDialect::Posix => format!(
                "{location} && unset CODEX_HOME && codex --dangerously-bypass-approvals-and-sandbox{resume}"
            ),
        };
        return Ok(Some(checked_provider_command("codex", &body, dialect)));
    }
    if agent_profile.starts_with("codex-")
        && let Some(spec) = resolve_codex_profile_spec(agent_profile, Some(profiles))?
        && spec.home == CodexHome::Official
    {
        let profile_name = spec.config_profile.as_deref().unwrap_or(agent_profile);
        let resume = safe_session
            .map(|session| format!(" resume {}", quote(session, dialect)))
            .unwrap_or_default();
        let warning = format!(
            "Codex 設定檔 ~/.codex/{profile_name}.config.toml 不存在，請確認檔案是否存在。"
        );
        let launch = format!("codex --profile {}{resume}", quote(profile_name, dialect));
        let body = match dialect {
            LaunchDialect::PowerShell => [
                location,
                "$env:CODEX_HOME=$null".to_owned(),
                format!("$profileToml = Join-Path $env:USERPROFILE ('.codex/{profile_name}.config.toml')"),
                format!(
                    "if (-not (Test-Path $profileToml)) {{ Write-Host {} -ForegroundColor Yellow }} else {{ {launch} }}",
                    quote(&warning, dialect)
                ),
            ]
            .join("; "),
            LaunchDialect::Posix => [
                location,
                "unset CODEX_HOME".to_owned(),
                format!("profile_toml=\"$HOME/.codex/{profile_name}.config.toml\""),
                format!(
                    "if [ ! -f \"$profile_toml\" ]; then printf '%s\\n' {}; else {launch}; fi",
                    quote(&warning, dialect)
                ),
            ]
            .join(" && "),
        };
        return Ok(Some(checked_provider_command("codex", &body, dialect)));
    }
    Ok(None)
}

/// Original PowerShell no-shim custom-profile wall, retained for parity fixtures.
pub fn custom_profile_env_lines(
    agent_profile: &str,
    profiles: &ProfileTable,
    proxy_url: &str,
) -> Vec<String> {
    let mut env = build_profile_env(agent_profile, proxy_url, Some(profiles), None);
    env.insert(
        "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS".to_owned(),
        "1".to_owned(),
    );
    env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "1".to_owned());
    env.into_iter()
        .map(|(key, value)| environment_statement(&key, &value, LaunchDialect::PowerShell))
        .collect()
}

/// Original local Codex `-c` fragment (private homes only).
pub fn codex_local_config_args(profile: &str, profiles: &ProfileTable) -> Result<String, String> {
    let Some(spec) = resolve_codex_profile_spec(profile, Some(profiles))? else {
        return Ok(String::new());
    };
    if spec.home != CodexHome::Private {
        return Ok(String::new());
    }
    let base_url = resolve_codex_base_url(profile, DEFAULT_PROXY_URL, Some(profiles));
    Ok(codex_provider_config_values(&spec, &base_url)
        .into_iter()
        .map(|value| format!("-c {}", quote(&value, LaunchDialect::PowerShell)))
        .collect::<Vec<_>>()
        .join(" "))
}

/// Original local Codex credential statement (private homes only).
pub fn codex_local_env(profile: &str, profiles: &ProfileTable) -> Result<String, String> {
    let Some(spec) = resolve_codex_profile_spec(profile, Some(profiles))? else {
        return Ok(String::new());
    };
    if spec.home != CodexHome::Private {
        return Ok(String::new());
    }
    let key = spec.launcher_env_key.as_deref().unwrap_or(&spec.env_key);
    let token = resolve_codex_auth_token(profile, Some(&spec), Some(profiles), DEFAULT_AUTH_TOKEN);
    Ok(format!(
        "{}; ",
        environment_statement(key, &token, LaunchDialect::PowerShell)
    ))
}

#[cfg(test)]
mod tests {
    use coterm_core::AgentApiImplementerCommandInput;

    use super::{
        LaunchDialect, build_agent_api_implementer_command_for_dialect,
        build_agent_launch_command_for_dialect, build_session_resume_command_for_dialect,
    };
    use crate::{
        agent_shims::AgentShimPaths,
        profiles_config::{ClaudeProfile, ProfileTable, build_active_profiles, default_profiles},
    };

    const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn input() -> AgentApiImplementerCommandInput {
        AgentApiImplementerCommandInput {
            cwd: r"D:\safe worktree".to_owned(),
            prompt: "implement 'quoted' task".to_owned(),
            session_id: SESSION_ID.to_owned(),
            proxy_url: "http://127.0.0.1:8787".to_owned(),
            auth_token: "test-token".to_owned(),
            resume: false,
        }
    }

    #[test]
    fn profiles_and_detection_agent_api_fresh_command_matches_powershell_contract() {
        let command =
            build_agent_api_implementer_command_for_dialect(&input(), LaunchDialect::PowerShell)
                .unwrap();
        assert_eq!(
            command,
            concat!(
                "if (!(Get-Command 'claude' -ErrorAction SilentlyContinue)) { ",
                "Write-Host '找不到 claude CLI（Claude Code），請先安裝：npm i -g @anthropic-ai/claude-code，裝好後重開終端再試。' -ForegroundColor Yellow ",
                "} else { Set-Location -LiteralPath 'D:\\safe worktree'; ",
                "$env:ANTHROPIC_BASE_URL='http://127.0.0.1:8787'; ",
                "$env:ANTHROPIC_AUTH_TOKEN='test-token'; ",
                "$env:ANTHROPIC_MODEL='my-glm-flash'; ",
                "$env:ANTHROPIC_SMALL_FAST_MODEL='claude-3-5-haiku-latest'; ",
                "$env:DISABLE_TELEMETRY='1'; $env:DISABLE_COST_WARNINGS='1'; ",
                "$env:CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS='1'; ",
                "$env:CLAUDE_CODE_DISABLE_AGENT_VIEW='1'; ",
                "$env:CLAUDE_CODE_ATTRIBUTION_HEADER='0'; ",
                "$env:CLAUDE_CODE_WORKFLOWS='1'; $env:DISABLE_GROWTHBOOK='1'; ",
                "claude --model 'my-glm-flash' --session-id '11111111-1111-4111-8111-111111111111' ",
                "-p 'implement ''quoted'' task' --teammate-mode in-process }"
            )
        );
        assert!(!command.contains("--resume"));
        assert!(!command.contains("dangerously-skip-permissions"));
    }

    #[test]
    fn profiles_and_detection_agent_api_correction_resumes_the_same_session() {
        let first =
            build_agent_api_implementer_command_for_dialect(&input(), LaunchDialect::PowerShell)
                .unwrap();
        let correction = build_agent_api_implementer_command_for_dialect(
            &AgentApiImplementerCommandInput {
                resume: true,
                ..input()
            },
            LaunchDialect::PowerShell,
        )
        .unwrap();
        assert_eq!(correction, first.replace("--session-id", "--resume"));
        assert!(correction.contains("--resume"));
        assert!(!correction.contains("--session-id"));
        assert!(!correction.contains("dangerously-skip-permissions"));
    }

    #[test]
    fn profiles_and_detection_agent_api_posix_command_quotes_all_dynamic_values() {
        let command = build_agent_api_implementer_command_for_dialect(
            &AgentApiImplementerCommandInput {
                cwd: "/tmp/林's worktree".to_owned(),
                prompt: "line one\nrun 'literal' $(command)".to_owned(),
                proxy_url: "http://127.0.0.1:8787/'proxy".to_owned(),
                auth_token: "tok'en".to_owned(),
                ..input()
            },
            LaunchDialect::Posix,
        )
        .unwrap();
        assert!(command.starts_with(
            "if ! command -v claude >/dev/null 2>&1; then printf '%s\\n' '找不到 claude CLI"
        ));
        assert!(command.contains("cd -- '/tmp/林'\\''s worktree' && "));
        assert!(
            command.contains("export ANTHROPIC_BASE_URL='http://127.0.0.1:8787/'\\''proxy' && ")
        );
        assert!(command.contains("export ANTHROPIC_AUTH_TOKEN='tok'\\''en' && "));
        assert!(command.contains(
            "claude --model 'my-glm-flash' --session-id '11111111-1111-4111-8111-111111111111' -p 'line one\nrun '\\''literal'\\'' $(command)' --teammate-mode in-process"
        ));
        assert!(command.ends_with("; fi"));
        assert!(!command.contains("Set-Location"));
        assert!(!command.contains("$env:"));
    }

    #[test]
    fn profiles_and_detection_agent_api_powershell_escapes_dynamic_single_quotes() {
        let command = build_agent_api_implementer_command_for_dialect(
            &AgentApiImplementerCommandInput {
                cwd: r"D:\林's worktree".to_owned(),
                prompt: "line one\nrun 'literal'".to_owned(),
                proxy_url: "http://127.0.0.1:8787/'proxy".to_owned(),
                auth_token: "tok'en".to_owned(),
                ..input()
            },
            LaunchDialect::PowerShell,
        )
        .unwrap();
        assert!(command.contains(r"Set-Location -LiteralPath 'D:\林''s worktree'"));
        assert!(command.contains("$env:ANTHROPIC_BASE_URL='http://127.0.0.1:8787/''proxy'"));
        assert!(command.contains("$env:ANTHROPIC_AUTH_TOKEN='tok''en'"));
        assert!(command.contains("-p 'line one\nrun ''literal'''"));
    }

    #[test]
    fn profiles_and_detection_agent_api_rejects_non_stable_uuid_versions_and_variants() {
        for session_id in [
            "missing-stable-id",
            "11111111-1111-0111-8111-111111111111",
            "11111111-1111-6111-8111-111111111111",
            "11111111-1111-4111-c111-111111111111",
            "{11111111-1111-4111-8111-111111111111}",
        ] {
            let error = build_agent_api_implementer_command_for_dialect(
                &AgentApiImplementerCommandInput {
                    session_id: session_id.to_owned(),
                    ..input()
                },
                LaunchDialect::Posix,
            )
            .unwrap_err();
            assert_eq!(
                error,
                "AgentApi implementer requires a stable UUID session ID."
            );
        }
    }

    #[test]
    fn profiles_and_detection_generic_launch_shrinks_to_shim_and_fails_closed() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("hot-model".to_owned());
        let paid = ClaudeProfile::new(false);
        let profiles = build_active_profiles(Some(&ProfileTable::from([
            ("claude-hot".to_owned(), custom),
            ("claude-paid".to_owned(), paid),
        ])));
        let shim = std::path::Path::new(if cfg!(windows) {
            r"C:\Coterm\agent-launchers"
        } else {
            "/tmp/Coterm/agent-launchers"
        });
        let command = build_agent_launch_command_for_dialect(
            "claude-hot",
            r"D:\work'space",
            Some("task 'quoted'"),
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            Some(shim),
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(command.contains("claude-hot.ps1'"));
        assert!(command.contains("-Resume '11111111-1111-4111-8111-111111111111'"));
        assert!(command.contains("-Task 'task ''quoted'''"));
        assert!(!command.contains("ANTHROPIC_"));
        for unsupported in ["claude-paid", "claude-ghost", "codex-official"] {
            assert!(
                build_agent_launch_command_for_dialect(
                    unsupported,
                    r"D:\work",
                    None,
                    None,
                    &profiles,
                    super::DEFAULT_PROXY_URL,
                    Some(shim),
                    &AgentShimPaths::default(),
                    LaunchDialect::PowerShell,
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn profiles_and_detection_generic_no_shim_custom_and_codex_walls_match_contract() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("hot-model".to_owned());
        custom.env.extend([
            ("ANTHROPIC_MODEL".to_owned(), Some("hot-model".to_owned())),
            (
                "CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_owned(),
                Some("150000".to_owned()),
            ),
        ]);
        let profiles = build_active_profiles(Some(&ProfileTable::from([(
            "claude-testx".to_owned(),
            custom,
        )])));
        let claude = build_agent_launch_command_for_dialect(
            "claude-testx",
            r"D:\proj",
            None,
            None,
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        for needle in [
            "$env:ANTHROPIC_MODEL='hot-model'",
            "$env:ANTHROPIC_BASE_URL='http://127.0.0.1:8787'",
            "$env:CLAUDE_CODE_MAX_CONTEXT_TOKENS='150000'",
            "$env:CLAUDE_CODE_DISABLE_AGENT_VIEW='1'",
        ] {
            assert!(claude.contains(needle), "missing {needle}");
        }
        let codex = build_agent_launch_command_for_dialect(
            "codex-local-main",
            "/tmp/work'space",
            Some("line one\n$(literal)"),
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::Posix,
        )
        .unwrap()
        .unwrap();
        assert!(codex.contains("-c 'model_provider=\"glm\"'"));
        assert!(codex.contains("-c 'model_context_window=170000'"));
        assert!(codex.contains("export GLM_API_KEY='coterm-local-dev'"));
        assert!(codex.contains(&format!("resume '{SESSION_ID}' 'line one\n$(literal)'")));
        assert!(!codex.contains("$env:"));
        assert!(!codex.contains("Set-Location"));
    }

    #[test]
    fn profiles_and_detection_session_resume_rebuilds_all_trusted_shim_profiles() {
        let paid = ClaudeProfile::new(false);
        let profiles = build_active_profiles(Some(&ProfileTable::from([(
            "claude-paid".to_owned(),
            paid,
        )])));
        let shim = std::path::Path::new(if cfg!(windows) {
            r"C:\Coterm\agent-launchers"
        } else {
            "/tmp/Coterm/agent-launchers"
        });
        for profile in ["claude-local-main", "claude-official", "claude-paid"] {
            let command = build_session_resume_command_for_dialect(
                profile,
                r"D:\work'space",
                Some(SESSION_ID),
                &profiles,
                super::DEFAULT_PROXY_URL,
                Some(shim),
                &AgentShimPaths::default(),
                LaunchDialect::PowerShell,
            )
            .unwrap()
            .unwrap();
            assert!(command.contains(&format!("{profile}.ps1")));
            assert!(command.contains(&format!("-Resume '{SESSION_ID}'")));
            assert!(!command.contains("ANTHROPIC_AUTH_TOKEN"));
        }
        let fresh = build_session_resume_command_for_dialect(
            "claude-local-main",
            r"D:\work",
            Some("bad'; Invoke-Evil"),
            &profiles,
            super::DEFAULT_PROXY_URL,
            Some(shim),
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(!fresh.contains("-Resume"));
        assert!(!fresh.contains("Invoke-Evil"));
        let gemini = build_session_resume_command_for_dialect(
            "gemini",
            r"D:\work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            Some(shim),
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(!gemini.contains("-Resume"));
        for unsupported in ["council", "gemini", "claude-unknown", "codex-unknown"] {
            assert!(
                build_session_resume_command_for_dialect(
                    unsupported,
                    r"D:\work",
                    Some(SESSION_ID),
                    &profiles,
                    super::DEFAULT_PROXY_URL,
                    None,
                    &AgentShimPaths::default(),
                    LaunchDialect::PowerShell,
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn profiles_and_detection_session_resume_powershell_official_fallbacks_match_contract() {
        let profiles = default_profiles();
        let claude = build_session_resume_command_for_dialect(
            "claude-official",
            r"D:\林's work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        for needle in [
            r"Set-Location -LiteralPath 'D:\林''s work'",
            "$env:ANTHROPIC_BASE_URL=$null",
            "$env:ANTHROPIC_AUTH_TOKEN=$null",
            "$env:ANTHROPIC_MODEL=$null",
            "$env:ANTHROPIC_SMALL_FAST_MODEL=$null",
            &format!(
                "claude --resume '{SESSION_ID}' --dangerously-skip-permissions --teammate-mode in-process"
            ),
        ] {
            assert!(claude.contains(needle), "missing {needle}: {claude}");
        }
        let codex = build_session_resume_command_for_dialect(
            "codex-official",
            r"D:\work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(codex.contains("$env:CODEX_HOME=$null"));
        assert!(codex.contains(&format!(
            "codex --dangerously-bypass-approvals-and-sandbox resume '{SESSION_ID}'"
        )));
        let team = build_session_resume_command_for_dialect(
            "codex-team",
            r"D:\work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(team.contains(
            "$profileToml = Join-Path $env:USERPROFILE ('.codex/codex-team.config.toml')"
        ));
        assert!(team.contains("Codex 設定檔 ~/.codex/codex-team.config.toml 不存在"));
        assert!(team.contains(&format!(
            "codex --profile 'codex-team' resume '{SESSION_ID}'"
        )));
    }

    #[test]
    fn profiles_and_detection_session_resume_posix_official_fallbacks_quote_data() {
        let profiles = default_profiles();
        let claude = build_session_resume_command_for_dialect(
            "claude-official",
            "/tmp/林's work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::Posix,
        )
        .unwrap()
        .unwrap();
        assert!(claude.contains("cd -- '/tmp/林'\\''s work'"));
        assert!(claude.contains(
            "unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN ANTHROPIC_MODEL ANTHROPIC_SMALL_FAST_MODEL"
        ));
        for variable in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
        ] {
            assert!(!claude.contains(&format!("export {variable}=")));
        }
        let team = build_session_resume_command_for_dialect(
            "codex-team",
            "/tmp/work",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::Posix,
        )
        .unwrap()
        .unwrap();
        assert!(team.contains("profile_toml=\"$HOME/.codex/codex-team.config.toml\""));
        assert!(team.contains("if [ ! -f \"$profile_toml\" ]"));
        assert!(team.contains(&format!(
            "codex --profile 'codex-team' resume '{SESSION_ID}'"
        )));
    }

    #[test]
    fn profiles_and_detection_session_resume_powershell_agy_fallback_uses_nonrecursive_lookup() {
        let profiles = default_profiles();
        let command = build_session_resume_command_for_dialect(
            "agy-claude-opus",
            r"D:\work'space",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        for needle in [
            r"Set-Location -LiteralPath 'D:\work''space'",
            "Get-Command 'agy' -CommandType Application -All",
            "Join-Path $env:LOCALAPPDATA 'agy\\bin\\agy.exe'",
            &format!(
                "& $agy --model 'claude-opus-5-5-high' --dangerously-skip-permissions --conversation '{SESSION_ID}'"
            ),
        ] {
            assert!(command.contains(needle), "missing {needle}: {command}");
        }
        assert!(!command.contains("claude --"));
        let fresh = build_session_resume_command_for_dialect(
            "agy",
            r"D:\work",
            Some("bad'; Invoke-Evil"),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::PowerShell,
        )
        .unwrap()
        .unwrap();
        assert!(fresh.contains("& $agy --dangerously-skip-permissions"));
        assert!(!fresh.contains("--model"));
        assert!(!fresh.contains("--conversation"));
        assert!(!fresh.contains("Invoke-Evil"));
    }

    #[test]
    fn profiles_and_detection_session_resume_posix_agy_fallback_quotes_and_checks_syntax() {
        let profiles = default_profiles();
        let command = build_session_resume_command_for_dialect(
            "agy-gemini-neon",
            "/tmp/work'space",
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::Posix,
        )
        .unwrap()
        .unwrap();
        for needle in [
            "cd -- '/tmp/work'\\''space'",
            "pwd -P",
            "$HOME/.local/bin/agy",
            &format!(
                "\"$agy\" --model 'gemini-4-neon-high' --dangerously-skip-permissions --conversation '{SESSION_ID}'"
            ),
        ] {
            assert!(command.contains(needle), "missing {needle}: {command}");
        }
        #[cfg(unix)]
        {
            let syntax = std::process::Command::new("bash")
                .args(["-n", "-c"])
                .arg(&command)
                .output()
                .unwrap();
            assert!(
                syntax.status.success(),
                "invalid generated POSIX command: {}\n{command}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }
        let fresh = build_session_resume_command_for_dialect(
            "agy",
            "/tmp/work",
            Some("bad'; $(Invoke-Evil)"),
            &profiles,
            super::DEFAULT_PROXY_URL,
            None,
            &AgentShimPaths::default(),
            LaunchDialect::Posix,
        )
        .unwrap()
        .unwrap();
        assert!(fresh.contains("\"$agy\" --dangerously-skip-permissions"));
        assert!(!fresh.contains("--model"));
        assert!(!fresh.contains("--conversation"));
        assert!(!fresh.contains("Invoke-Evil"));
        assert!(
            build_session_resume_command_for_dialect(
                "agy-unknown",
                "/tmp/work",
                Some(SESSION_ID),
                &profiles,
                super::DEFAULT_PROXY_URL,
                None,
                &AgentShimPaths::default(),
                LaunchDialect::Posix,
            )
            .unwrap()
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn profiles_and_detection_generated_posix_launch_executes_fake_claude_in_real_bash() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        use crate::agent_shims::ensure_agent_shims;

        let temp = tempfile::TempDir::new().unwrap();
        let bin = temp.path().join("bin");
        let project = temp.path().join("work space");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&project).unwrap();
        let claude = bin.join("claude");
        fs::write(
            &claude,
            "#!/usr/bin/env bash\nprintf 'model=%s\\nurl=%s\\nargs=' \"$ANTHROPIC_MODEL\" \"$ANTHROPIC_BASE_URL\" > \"$COTERM_TEST_AGENT_LOG\"\nprintf '<%s>' \"$@\" >> \"$COTERM_TEST_AGENT_LOG\"\n",
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        let profiles = default_profiles();
        let launchers = ensure_agent_shims(
            temp.path(),
            "http://127.0.0.1:8787",
            &profiles,
            &AgentShimPaths::default(),
        )
        .unwrap();
        let log = temp.path().join("agent.log");
        let command = super::build_agent_launch_command(
            "claude-local-main",
            &project.to_string_lossy(),
            Some("task with 'quotes' and $(literal)"),
            Some(SESSION_ID),
            &profiles,
            super::DEFAULT_PROXY_URL,
            Some(&launchers),
        )
        .unwrap()
        .unwrap();
        let status = Command::new("/bin/bash")
            .arg("-c")
            .arg(command)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.to_string_lossy()))
            .env("COTERM_TEST_AGENT_LOG", &log)
            .status()
            .unwrap();
        assert!(status.success());
        let launch = fs::read_to_string(log).unwrap();
        assert!(launch.contains("model=my-glm-flash\n"));
        assert!(launch.contains("url=http://127.0.0.1:8787\n"));
        assert!(launch.contains(&format!("<--resume><{SESSION_ID}>")));
        assert!(launch.contains("<-p><task with 'quotes' and $(literal)>"));
    }
}
