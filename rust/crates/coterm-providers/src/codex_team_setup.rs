//! Codex Team config bootstrap (work #100 follow-up): renders the bundled
//! `codex-team.config.toml.example` template into `~/.codex/codex-team.config.toml`
//! with machine paths filled in, so `codex --profile codex-team` works out of the
//! box instead of silently running plain Codex when the file is hand-made/missing.
//!
//! Ported verbatim from Electron's `providers/codex-team-setup.ts`. Pure
//! fs/path/toml — no shell execution, never panics toward callers.
//!
//! Template contract (shared with the bridge-port teammate, verbatim):
//! - first line: `# coterm-managed: codex-team v1`
//! - `"__NODE__"` → the caller-supplied node executable, JSON-quoted
//! - `"__BRIDGE__"` → absolute path of bridge.mjs (forward slashes), JSON-quoted
//! - `__PROXY__` → proxy base URL without trailing slash (bare token; covers
//!   both `"__PROXY__"` and `"__PROXY__/v1"` inside quotes)
//!
//! Never touches `~/.codex/config.toml` or `auth.json`; never throws to callers.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

pub const CODEX_TEAM_MARKER: &str = "# coterm-managed: codex-team v1";
pub const CODEX_TEAM_TEMPLATE_NAME: &str = "codex-team.config.toml.example";
pub const CODEX_TEAM_CONFIG_NAME: &str = "codex-team.config.toml";

static LEFTOVER_PLACEHOLDERS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"__[A-Za-z0-9_]+__").expect("static placeholder regex"));

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodexTeamSetupStatus {
    /// Wrote a fresh config.
    Rendered,
    /// Rendered output byte-identical to what's on disk.
    Unchanged,
    /// Existing non-managed file preserved as a backup, then overwritten.
    BackedUp,
    MissingTemplate,
    Error,
}

impl CodexTeamSetupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rendered => "rendered",
            Self::Unchanged => "unchanged",
            Self::BackedUp => "backed-up",
            Self::MissingTemplate => "missing-template",
            Self::Error => "error",
        }
    }
}

pub fn codex_team_config_path(codex_dir: &Path) -> PathBuf {
    codex_dir.join(CODEX_TEAM_CONFIG_NAME)
}

/// Default `~/.codex` honouring the platform's home variable.
pub fn default_codex_dir() -> PathBuf {
    home_directory().join(".codex")
}

/// Template dir from the bundling contract: packaged → resources/codex-team,
/// dev → <app>/tools/codex-team.
pub fn resolve_codex_team_template_dir(
    is_packaged: bool,
    resources_path: &Path,
    app_path: &Path,
) -> PathBuf {
    if is_packaged {
        resources_path.join("codex-team")
    } else {
        app_path.join("tools").join("codex-team")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CodexTeamRenderInputs<'a> {
    pub node: &'a str,
    pub bridge: &'a str,
    pub proxy: &'a str,
}

/// Fill the template placeholders. Quoted forms go first for node/bridge
/// (JSON string quoting is valid TOML basic-string quoting), then the bare
/// token as a fallback for hand-variants; `__PROXY__` stays a plain URL so both
/// `"__PROXY__"` and `"__PROXY__/v1"` resolve inside quotes.
///
/// JSON encoding is infallible for `&str`; on the theoretical failure the raw
/// string is used unchanged rather than panicking.
pub fn render_codex_team_config(template: &str, inputs: &CodexTeamRenderInputs<'_>) -> String {
    let proxy = inputs.proxy.trim_end_matches('/');
    let node_json = json_quote(inputs.node);
    let bridge_json = json_quote(inputs.bridge);
    template
        .replace("\"__NODE__\"", &node_json)
        .replace("\"__BRIDGE__\"", &bridge_json)
        .replace("__NODE__", &node_json)
        .replace("__BRIDGE__", &bridge_json)
        .replace("__PROXY__", proxy)
}

fn json_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// Borrowed inputs for [`ensure_codex_team_config`].
#[derive(Clone, Debug)]
pub struct CodexTeamSetupOptions<'a> {
    pub template_dir: &'a Path,
    pub exec_path: &'a Path,
    pub proxy_url: &'a str,
    /// Defaults to `~/.codex`.
    pub codex_dir: Option<&'a Path>,
}

/// Ensure `~/.codex/codex-team.config.toml` exists and is coterm-managed.
/// - on-disk file identical → no-op (`unchanged`)
/// - on-disk file with the coterm-managed marker → overwrite
/// - on-disk file WITHOUT the marker (hand-made/prototype) → copy to
///   `codex-team.config.toml.backup-<epoch-millis>` first, then overwrite
/// - any leftover `__...__` placeholder or unparseable output → do NOT write
///   (contract mismatch — the bridge-port template delivers the placeholders)
pub fn ensure_codex_team_config(options: &CodexTeamSetupOptions<'_>) -> CodexTeamSetupStatus {
    let codex_dir = options
        .codex_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_dir);
    let template_path = options.template_dir.join(CODEX_TEAM_TEMPLATE_NAME);
    let template = match read_optional(&template_path) {
        Ok(Some(template)) => template,
        Ok(None) => return CodexTeamSetupStatus::MissingTemplate,
        Err(error) => return fail("codex-team.setup-failed", &template_path, &error),
    };
    if !template.starts_with(CODEX_TEAM_MARKER) {
        tracing::warn!(
            target: "provider",
            event = "codex-team.template-invalid",
            template_path = %template_path.display(),
            "codex-team.config.toml.example does not start with the coterm-managed marker; not writing."
        );
        return CodexTeamSetupStatus::MissingTemplate;
    }
    let bridge_path = options
        .template_dir
        .join("bridge.mjs")
        .to_string_lossy()
        .replace('\\', "/");
    let rendered = render_codex_team_config(
        &template,
        &CodexTeamRenderInputs {
            node: &options.exec_path.to_string_lossy(),
            bridge: &bridge_path,
            proxy: options.proxy_url,
        },
    );
    let leftovers = LEFTOVER_PLACEHOLDERS
        .find_iter(&rendered)
        .map(|matched| matched.as_str().to_owned())
        .collect::<BTreeSet<_>>();
    if !leftovers.is_empty() {
        tracing::warn!(
            target: "provider",
            event = "codex-team.template-leftovers",
            placeholders = ?leftovers,
            "codex-team template has unresolved placeholders; not writing. Update the bundled template."
        );
        return CodexTeamSetupStatus::Error;
    }
    if let Err(error) = toml::from_str::<toml::Value>(&rendered) {
        tracing::warn!(
            target: "provider",
            event = "codex-team.render-invalid",
            error = %error,
            "Rendered codex-team.config.toml does not parse as TOML; not writing."
        );
        return CodexTeamSetupStatus::Error;
    }
    let target = codex_team_config_path(&codex_dir);
    let mut status = CodexTeamSetupStatus::Rendered;
    match read_optional(&target) {
        Ok(Some(current)) => {
            if current == rendered {
                return CodexTeamSetupStatus::Unchanged;
            }
            if !current.starts_with(CODEX_TEAM_MARKER) {
                let backup_path = codex_dir.join(format!(
                    "{CODEX_TEAM_CONFIG_NAME}.backup-{}",
                    epoch_millis()
                ));
                if let Err(error) = fs::copy(&target, &backup_path) {
                    return fail("codex-team.setup-failed", &target, &error);
                }
                status = CodexTeamSetupStatus::BackedUp;
            }
        }
        Ok(None) => {
            if let Err(error) = fs::create_dir_all(&codex_dir) {
                return fail("codex-team.setup-failed", &target, &error);
            }
        }
        Err(error) => return fail("codex-team.setup-failed", &target, &error),
    }
    if let Err(error) = fs::write(&target, rendered.as_bytes()) {
        return fail("codex-team.setup-failed", &target, &error);
    }
    tracing::info!(
        target: "provider",
        event = "codex-team.config.ready",
        target = %target.display(),
        status = status.as_str(),
        "Codex Team config written from the bundled template."
    );
    status
}

fn fail(event: &str, path: &Path, error: &io::Error) -> CodexTeamSetupStatus {
    tracing::warn!(
        target: "provider",
        event,
        path = %path.display(),
        error = %error,
        "Codex Team config setup failed; keeping the existing file untouched."
    );
    CodexTeamSetupStatus::Error
}

/// Read text with Node-compatible lossy UTF-8 replacement; `None` when absent.
fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn home_directory() -> PathBuf {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{
        CODEX_TEAM_MARKER, CodexTeamRenderInputs, CodexTeamSetupOptions, CodexTeamSetupStatus,
        codex_team_config_path, ensure_codex_team_config, render_codex_team_config,
        resolve_codex_team_template_dir,
    };

    const TEMPLATE: &str = concat!(
        "# coterm-managed: codex-team v1\n",
        "model = \"gpt-6.1-sol\"\n",
        "model_provider = \"openai\"\n\n",
        "[model_providers.team_free]\n",
        "name = \"Friend server models via local proxy\"\n",
        "base_url = \"__PROXY__/v1\"\n",
        "wire_api = \"responses\"\n",
        "experimental_bearer_token = \"free-backend\"\n",
        "requires_openai_auth = false\n\n",
        "[mcp_servers.codex_team]\n",
        "command = \"__NODE__\"\n",
        "args = [\"__BRIDGE__\"]\n",
        "env = { ELECTRON_RUN_AS_NODE = \"1\", CODEX_TEAM_PROXY_URL = \"__PROXY__\" }\n",
        "startup_timeout_sec = 15\n",
        "default_tools_approval_mode = \"auto\"\n",
    );

    struct Fixture {
        _template_root: TempDir,
        _codex_root: TempDir,
        template_dir: std::path::PathBuf,
        codex_dir: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let template_root = TempDir::new().unwrap();
        let codex_root = TempDir::new().unwrap();
        let template_dir = template_root.path().to_path_buf();
        let codex_dir = codex_root.path().to_path_buf();
        fs::write(
            template_dir.join("codex-team.config.toml.example"),
            TEMPLATE,
        )
        .unwrap();
        Fixture {
            _template_root: template_root,
            _codex_root: codex_root,
            template_dir,
            codex_dir,
        }
    }

    fn options(fixture: &Fixture) -> CodexTeamSetupOptions<'_> {
        CodexTeamSetupOptions {
            template_dir: &fixture.template_dir,
            exec_path: std::path::Path::new("C:/Program Files/nodejs/node.exe"),
            proxy_url: "http://127.0.0.1:8787/",
            codex_dir: Some(&fixture.codex_dir),
        }
    }

    #[test]
    fn agent_setup_codex_team_render_fills_paths_and_leaves_no_placeholders() {
        let node = "C:/Program Files/nodejs/node.exe";
        let bridge = "D:/Coterm/tools/codex-team/bridge.mjs";
        let rendered = render_codex_team_config(
            TEMPLATE,
            &CodexTeamRenderInputs {
                node,
                bridge,
                proxy: "http://127.0.0.1:8787/",
            },
        );
        assert!(!rendered.contains("__NODE__"));
        assert!(!rendered.contains("__BRIDGE__"));
        assert!(!rendered.contains("__PROXY__"));
        assert!(rendered.contains("command = \"C:/Program Files/nodejs/node.exe\""));
        assert!(rendered.contains("args = [\"D:/Coterm/tools/codex-team/bridge.mjs\"]"));
        assert!(rendered.contains("base_url = \"http://127.0.0.1:8787/v1\""));
        assert!(rendered.contains("CODEX_TEAM_PROXY_URL = \"http://127.0.0.1:8787\""));
        assert!(rendered.starts_with(CODEX_TEAM_MARKER));
    }

    #[test]
    fn agent_setup_codex_team_renders_fresh_then_reports_unchanged() {
        let fixture = fixture();
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::Rendered
        );
        let target = codex_team_config_path(&fixture.codex_dir);
        let content = fs::read_to_string(&target).unwrap();
        assert!(content.starts_with(CODEX_TEAM_MARKER));
        assert!(content.contains("base_url = \"http://127.0.0.1:8787/v1\""));
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::Unchanged
        );
    }

    #[test]
    fn agent_setup_codex_team_backs_up_hand_made_file_before_overwrite() {
        let fixture = fixture();
        let target = codex_team_config_path(&fixture.codex_dir);
        fs::write(&target, "model = \"gpt-5\"\n# my own tweaks\n").unwrap();
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::BackedUp
        );
        let backups = fs::read_dir(&fixture.codex_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("codex-team.config.toml.backup-"))
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert!(
            fs::read_to_string(fixture.codex_dir.join(&backups[0]))
                .unwrap()
                .contains("# my own tweaks")
        );
        assert!(
            fs::read_to_string(&target)
                .unwrap()
                .starts_with(CODEX_TEAM_MARKER)
        );
    }

    #[test]
    fn agent_setup_codex_team_overwrites_managed_file_without_backup() {
        let fixture = fixture();
        let target = codex_team_config_path(&fixture.codex_dir);
        ensure_codex_team_config(&options(&fixture));
        let edited = fs::read_to_string(&target)
            .unwrap()
            .replace("gpt-6.1-sol", "gpt-6.2-sol");
        fs::write(&target, edited).unwrap();
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::Rendered
        );
        assert!(
            fs::read_dir(&fixture.codex_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("codex-team.config.toml.backup-"))
                .count()
                == 0
        );
        assert!(target.exists());
    }

    #[test]
    fn agent_setup_codex_team_missing_template_writes_nothing() {
        let fixture = fixture();
        fs::write(
            fixture.template_dir.join("codex-team.config.toml.example"),
            "model = \"gpt-5\"\n",
        )
        .unwrap();
        let target = codex_team_config_path(&fixture.codex_dir);
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::MissingTemplate
        );
        assert!(!target.exists());
    }

    #[test]
    fn agent_setup_codex_team_leftover_placeholder_is_an_error() {
        let fixture = fixture();
        fs::write(
            fixture.template_dir.join("codex-team.config.toml.example"),
            TEMPLATE.replace(
                "base_url = \"__PROXY__/v1\"",
                "base_url = \"__LEFTOVER__/v1\"",
            ),
        )
        .unwrap();
        let target = codex_team_config_path(&fixture.codex_dir);
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::Error
        );
        assert!(!target.exists());
    }

    #[test]
    fn agent_setup_codex_team_invalid_toml_is_an_error() {
        let fixture = fixture();
        fs::write(
            fixture.template_dir.join("codex-team.config.toml.example"),
            format!("{CODEX_TEAM_MARKER}\nmodel = [unterminated\n"),
        )
        .unwrap();
        let target = codex_team_config_path(&fixture.codex_dir);
        assert_eq!(
            ensure_codex_team_config(&options(&fixture)),
            CodexTeamSetupStatus::Error
        );
        assert!(!target.exists());
    }

    #[test]
    fn agent_setup_codex_team_template_dir_uses_resources_when_packaged() {
        assert_eq!(
            resolve_codex_team_template_dir(
                true,
                std::path::Path::new("C:/App/resources"),
                std::path::Path::new("C:/App"),
            ),
            std::path::Path::new("C:/App/resources").join("codex-team")
        );
        assert_eq!(
            resolve_codex_team_template_dir(
                false,
                std::path::Path::new("C:/App/resources"),
                std::path::Path::new("D:/Coterm"),
            ),
            std::path::Path::new("D:/Coterm")
                .join("tools")
                .join("codex-team")
        );
    }
}
