//! coterm-at bootstrap: teach the agents in Coterm panes about the `cot` mail
//! CLI (cross-pane @-mentions).
//!
//! Ported verbatim from Electron's `providers/coterm-at-setup.ts`. Pure fs —
//! no shell execution, never panics toward callers.
//!
//! Two surfaces, both best-effort and non-destructive:
//!
//! 1. Claude Code skill — copies the bundled SKILL.md into
//!    `~/.claude/skills/coterm-at/SKILL.md`. Updated in place ONLY when the
//!    bundled version stamp is newer; a copy without the coterm-managed stamp
//!    (user-edited or hand-made) is never clobbered — it stays and we log.
//!
//! 2. Codex — codex CLI has no skills dir contract, so a small protocol block
//!    is maintained inside `~/.codex/AGENTS.md` between a managed marker pair:
//!    created if missing, appended if absent, replaced between markers when the
//!    version moves. A start marker without its end marker is left alone.
//!
//! Bundling contract (same as codex-team): packaged → resources/coterm-at,
//! dev → <app>/tools/coterm-at.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use serde::Serialize;

pub const COTERM_AT_STAMP_PREFIX: &str = "coterm-managed: coterm-at v";
pub const COTERM_AT_SKILL_NAME: &str = "SKILL.md";
pub const COTERM_AT_BLOCK_TEMPLATE_NAME: &str = "agents-block.md";
pub const COTERM_AT_BLOCK_TEMPLATE_VERSION: u32 = 3;

static STAMP_VERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(&format!(
        "{}([0-9]+)",
        regex::escape(COTERM_AT_STAMP_PREFIX)
    ))
    .expect("static stamp regex")
});
static BLOCK_START: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?m)^<!-- coterm-at:managed-block v([0-9]+) -->$")
        .expect("static block start regex")
});
static BLOCK_END: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?m)^<!-- /coterm-at:managed-block -->$").expect("static block end regex")
});

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CotermAtSkillStatus {
    /// Fresh copy written.
    Installed,
    /// Stamped older copy replaced with the bundled version.
    Updated,
    /// Bundled byte-identical, or same stamp version already there.
    Unchanged,
    /// On-disk file has no coterm-managed stamp — left untouched.
    KeptUserCopy,
    MissingTemplate,
    Error,
}

impl CotermAtSkillStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::KeptUserCopy => "kept-user-copy",
            Self::MissingTemplate => "missing-template",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CotermAtBlockStatus {
    /// Block appended / file created.
    Written,
    /// Existing managed block replaced.
    Updated,
    /// Managed block already byte-identical, or unpaired markers left alone.
    Unchanged,
    MissingTemplate,
    Error,
}

impl CotermAtBlockStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::MissingTemplate => "missing-template",
            Self::Error => "error",
        }
    }
}

/// Combined result of [`ensure_coterm_at_setup`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct CotermAtSetupStatuses {
    pub skill: CotermAtSkillStatus,
    pub codex_block: CotermAtBlockStatus,
}

/// Template dir from the bundling contract: packaged → resources/coterm-at,
/// dev → <app>/tools/coterm-at.
pub fn resolve_coterm_at_template_dir(
    is_packaged: bool,
    resources_path: &Path,
    app_path: &Path,
) -> PathBuf {
    if is_packaged {
        resources_path.join("coterm-at")
    } else {
        app_path.join("tools").join("coterm-at")
    }
}

/// Stamp version inside a SKILL.md copy, or `None` when the stamp is absent
/// (user copy).
pub fn coterm_at_stamp_version(text: &str) -> Option<u32> {
    STAMP_VERSION
        .captures(text)
        .and_then(|captures| captures.get(1))
        .and_then(|matched| matched.as_str().parse().ok())
}

pub fn coterm_at_skill_path(claude_dir: &Path) -> PathBuf {
    claude_dir
        .join("skills")
        .join("coterm-at")
        .join(COTERM_AT_SKILL_NAME)
}

pub fn default_claude_dir() -> PathBuf {
    home_directory().join(".claude")
}

pub fn default_codex_dir() -> PathBuf {
    home_directory().join(".codex")
}

/// Shared options for the skill installer.
#[derive(Clone, Debug)]
pub struct CotermAtSkillOptions<'a> {
    pub template_dir: &'a Path,
    /// Defaults to `~/.claude`.
    pub claude_dir: Option<&'a Path>,
}

/// Shared options for the Codex AGENTS.md block installer.
#[derive(Clone, Debug)]
pub struct CotermAtBlockOptions<'a> {
    pub template_dir: &'a Path,
    /// Defaults to `~/.codex`.
    pub codex_dir: Option<&'a Path>,
}

pub fn ensure_coterm_at_skill(options: &CotermAtSkillOptions<'_>) -> CotermAtSkillStatus {
    let template_path = options.template_dir.join(COTERM_AT_SKILL_NAME);
    let bundled = match read_lossy(&template_path) {
        Ok(Some(bundled)) => bundled,
        Ok(None) => return CotermAtSkillStatus::MissingTemplate,
        Err(error) => return skill_failed(&template_path, &error),
    };
    let Some(bundled_version) = coterm_at_stamp_version(&bundled) else {
        tracing::warn!(
            target: "provider",
            event = "coterm-at.template-invalid",
            template_path = %template_path.display(),
            "coterm-at SKILL.md template has no coterm-managed stamp; not writing."
        );
        return CotermAtSkillStatus::MissingTemplate;
    };
    let claude_dir = options
        .claude_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_claude_dir);
    let target = coterm_at_skill_path(&claude_dir);
    let mut status = CotermAtSkillStatus::Installed;
    match read_lossy(&target) {
        Ok(Some(current)) => {
            if current == bundled {
                return CotermAtSkillStatus::Unchanged;
            }
            let Some(current_version) = coterm_at_stamp_version(&current) else {
                // User's own file (or an app version before the stamp): never clobber.
                tracing::info!(
                    target: "provider",
                    event = "coterm-at.skill.user-copy",
                    target = %target.display(),
                    "coterm-at SKILL.md on disk has no coterm-managed stamp; keeping it untouched."
                );
                return CotermAtSkillStatus::KeptUserCopy;
            };
            if current_version >= bundled_version {
                return CotermAtSkillStatus::Unchanged;
            }
            status = CotermAtSkillStatus::Updated;
            if let Err(error) = fs::copy(&template_path, &target) {
                return skill_failed(&target, &error);
            }
        }
        Ok(None) => {
            let skill_dir = claude_dir.join("skills").join("coterm-at");
            if let Err(error) = fs::create_dir_all(&skill_dir) {
                return skill_failed(&skill_dir, &error);
            }
            if let Err(error) = fs::copy(&template_path, &target) {
                return skill_failed(&target, &error);
            }
        }
        Err(error) => return skill_failed(&target, &error),
    }
    tracing::info!(
        target: "provider",
        event = "coterm-at.skill.ready",
        target = %target.display(),
        version = bundled_version,
        status = status.as_str(),
        "coterm-at Claude skill written from the bundled template."
    );
    status
}

/// Maintain the coterm-at block inside `~/.codex/AGENTS.md`. Marker semantics:
/// - no file → create the file containing only the block
/// - file without block → append "\n\n" + block
/// - file with a managed block (start+end markers) → replace in place; identical → `unchanged`
/// - start marker without end marker → leave the file alone (log warn)
pub fn ensure_coterm_at_codex_block(options: &CotermAtBlockOptions<'_>) -> CotermAtBlockStatus {
    let template_path = options.template_dir.join(COTERM_AT_BLOCK_TEMPLATE_NAME);
    let raw = match read_lossy(&template_path) {
        Ok(Some(raw)) => raw,
        Ok(None) => return CotermAtBlockStatus::MissingTemplate,
        Err(error) => return block_failed(&template_path, &error),
    };
    let block = raw.replace("\r\n", "\n").trim_end().to_owned();
    let start_marker =
        format!("<!-- coterm-at:managed-block v{COTERM_AT_BLOCK_TEMPLATE_VERSION} -->");
    if !block.starts_with(&start_marker) {
        tracing::warn!(
            target: "provider",
            event = "coterm-at.block-template-invalid",
            template_path = %template_path.display(),
            "coterm-at agents-block.md does not start with its managed-block marker; not writing."
        );
        return CotermAtBlockStatus::MissingTemplate;
    }
    let codex_dir = options
        .codex_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_dir);
    let target = codex_dir.join("AGENTS.md");
    let current = match read_lossy(&target) {
        Ok(Some(current)) => current,
        Ok(None) => {
            if let Err(error) = fs::create_dir_all(&codex_dir) {
                return block_failed(&codex_dir, &error);
            }
            if let Err(error) = fs::write(&target, format!("{block}\n").as_bytes()) {
                return block_failed(&target, &error);
            }
            return CotermAtBlockStatus::Written;
        }
        Err(error) => return block_failed(&target, &error),
    };
    let start_match = BLOCK_START.find(&current);
    let end_match = BLOCK_END.find(&current);
    if start_match.is_none() && end_match.is_none() {
        let next = format!("{}\n\n{block}\n", current.trim_end());
        if let Err(error) = fs::write(&target, next.as_bytes()) {
            return block_failed(&target, &error);
        }
        return CotermAtBlockStatus::Written;
    }
    let (Some(start_match), Some(end_match)) = (start_match, end_match) else {
        return unpaired(&target);
    };
    if end_match.start() < start_match.start() {
        return unpaired(&target);
    }
    let before = current[..start_match.start()].trim_end();
    let after = current[end_match.end()..].trim_start();
    let next = format!("{before}\n\n{block}\n{after}")
        .trim_end()
        .to_owned()
        + "\n";
    if next == current {
        return CotermAtBlockStatus::Unchanged;
    }
    if let Err(error) = fs::write(&target, next.as_bytes()) {
        return block_failed(&target, &error);
    }
    CotermAtBlockStatus::Updated
}

/// One-call orchestrator used by app bootstrap. Never panics.
pub fn ensure_coterm_at_setup(
    template_dir: &Path,
    claude_dir: Option<&Path>,
    codex_dir: Option<&Path>,
) -> CotermAtSetupStatuses {
    CotermAtSetupStatuses {
        skill: ensure_coterm_at_skill(&CotermAtSkillOptions {
            template_dir,
            claude_dir,
        }),
        codex_block: ensure_coterm_at_codex_block(&CotermAtBlockOptions {
            template_dir,
            codex_dir,
        }),
    }
}

fn unpaired(target: &Path) -> CotermAtBlockStatus {
    tracing::warn!(
        target: "provider",
        event = "coterm-at.block-markers-unpaired",
        target = %target.display(),
        "AGENTS.md has an unpaired coterm-at managed-block marker; leaving the file untouched."
    );
    CotermAtBlockStatus::Unchanged
}

fn skill_failed(path: &Path, error: &io::Error) -> CotermAtSkillStatus {
    tracing::warn!(
        target: "provider",
        event = "coterm-at.skill-failed",
        path = %path.display(),
        error = %error,
        "coterm-at skill setup failed; keeping the existing file untouched."
    );
    CotermAtSkillStatus::Error
}

fn block_failed(path: &Path, error: &io::Error) -> CotermAtBlockStatus {
    tracing::warn!(
        target: "provider",
        event = "coterm-at.block-failed",
        path = %path.display(),
        error = %error,
        "coterm-at AGENTS.md block setup failed; keeping the file untouched."
    );
    CotermAtBlockStatus::Error
}

/// Read UTF-8 text with Node-compatible lossy replacement; `None` when absent.
fn read_lossy(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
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
        COTERM_AT_STAMP_PREFIX, CotermAtBlockOptions, CotermAtBlockStatus, CotermAtSkillOptions,
        CotermAtSkillStatus, coterm_at_skill_path, coterm_at_stamp_version,
        ensure_coterm_at_codex_block, ensure_coterm_at_setup, ensure_coterm_at_skill,
    };

    const SKILL_TEMPLATE: &str = concat!(
        "---\n",
        "name: coterm-at\n",
        "description: test\n",
        "---\n\n",
        "<!-- coterm-managed: coterm-at v2 -->\n\n",
        "# Coterm pane mail (@-mentions)\n\n",
        "cot @codex-2 hello\n",
    );

    const BLOCK_TEMPLATE: &str = concat!(
        "<!-- coterm-at:managed-block v3 -->\n",
        "Send: `cot @claude-1 <short message>`.\n",
        "<!-- /coterm-at:managed-block -->",
    );

    struct Fixture {
        _template_root: TempDir,
        _claude_root: TempDir,
        _codex_root: TempDir,
        template_dir: std::path::PathBuf,
        claude_dir: std::path::PathBuf,
        codex_dir: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let template_root = TempDir::new().unwrap();
        let claude_root = TempDir::new().unwrap();
        let codex_root = TempDir::new().unwrap();
        let template_dir = template_root.path().to_path_buf();
        fs::write(template_dir.join("SKILL.md"), SKILL_TEMPLATE).unwrap();
        fs::write(template_dir.join("agents-block.md"), BLOCK_TEMPLATE).unwrap();
        Fixture {
            template_dir,
            claude_dir: claude_root.path().to_path_buf(),
            codex_dir: codex_root.path().to_path_buf(),
            _template_root: template_root,
            _claude_root: claude_root,
            _codex_root: codex_root,
        }
    }

    fn skill_options(fixture: &Fixture) -> CotermAtSkillOptions<'_> {
        CotermAtSkillOptions {
            template_dir: &fixture.template_dir,
            claude_dir: Some(&fixture.claude_dir),
        }
    }

    fn block_options(fixture: &Fixture) -> CotermAtBlockOptions<'_> {
        CotermAtBlockOptions {
            template_dir: &fixture.template_dir,
            codex_dir: Some(&fixture.codex_dir),
        }
    }

    #[test]
    fn agent_setup_coterm_at_skill_installs_then_reports_unchanged() {
        let fixture = fixture();
        let target = coterm_at_skill_path(&fixture.claude_dir);
        assert_eq!(
            ensure_coterm_at_skill(&skill_options(&fixture)),
            CotermAtSkillStatus::Installed
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), SKILL_TEMPLATE);
        assert_eq!(
            ensure_coterm_at_skill(&skill_options(&fixture)),
            CotermAtSkillStatus::Unchanged
        );
    }

    #[test]
    fn agent_setup_coterm_at_skill_updates_older_stamped_copy() {
        let fixture = fixture();
        let target = coterm_at_skill_path(&fixture.claude_dir);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(
            &target,
            format!("<!-- {COTERM_AT_STAMP_PREFIX}0 -->\nold body\n"),
        )
        .unwrap();
        assert_eq!(
            ensure_coterm_at_skill(&skill_options(&fixture)),
            CotermAtSkillStatus::Updated
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), SKILL_TEMPLATE);
    }

    #[test]
    fn agent_setup_coterm_at_skill_never_clobbers_unstamped_copy() {
        let fixture = fixture();
        let target = coterm_at_skill_path(&fixture.claude_dir);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "# my hand-written skill\n").unwrap();
        assert_eq!(
            ensure_coterm_at_skill(&skill_options(&fixture)),
            CotermAtSkillStatus::KeptUserCopy
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "# my hand-written skill\n"
        );
    }

    #[test]
    fn agent_setup_coterm_at_skill_missing_template_or_stamp() {
        let fixture = fixture();
        let empty = TempDir::new().unwrap();
        let empty_options = CotermAtSkillOptions {
            template_dir: empty.path(),
            claude_dir: Some(&fixture.claude_dir),
        };
        assert_eq!(
            ensure_coterm_at_skill(&empty_options),
            CotermAtSkillStatus::MissingTemplate
        );
        fs::write(empty.path().join("SKILL.md"), "# no stamp here\n").unwrap();
        assert_eq!(
            ensure_coterm_at_skill(&empty_options),
            CotermAtSkillStatus::MissingTemplate
        );
    }

    #[test]
    fn agent_setup_coterm_at_block_creates_file_when_missing() {
        let fixture = fixture();
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::Written
        );
        assert_eq!(
            fs::read_to_string(fixture.codex_dir.join("AGENTS.md")).unwrap(),
            format!("{BLOCK_TEMPLATE}\n")
        );
    }

    #[test]
    fn agent_setup_coterm_at_block_appends_and_then_unchanged() {
        let fixture = fixture();
        let agents = fixture.codex_dir.join("AGENTS.md");
        fs::write(&agents, "# my own codex notes\n").unwrap();
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::Written
        );
        let out = fs::read_to_string(&agents).unwrap();
        assert!(out.contains("# my own codex notes"));
        assert!(out.contains(BLOCK_TEMPLATE));
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::Unchanged
        );
    }

    #[test]
    fn agent_setup_coterm_at_block_replaces_older_block_in_place() {
        let fixture = fixture();
        let agents = fixture.codex_dir.join("AGENTS.md");
        let stale = concat!(
            "# my own codex notes\n\n",
            "<!-- coterm-at:managed-block v0 -->\n",
            "stale text\n",
            "<!-- /coterm-at:managed-block -->\n\n",
            "trailing notes\n",
        );
        fs::write(&agents, stale).unwrap();
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::Updated
        );
        let out = fs::read_to_string(&agents).unwrap();
        assert!(out.contains("# my own codex notes"));
        assert!(out.contains(BLOCK_TEMPLATE));
        assert!(out.contains("trailing notes"));
        assert!(!out.contains("stale text"));
    }

    #[test]
    fn agent_setup_coterm_at_block_leaves_unpaired_markers_untouched() {
        let fixture = fixture();
        let agents = fixture.codex_dir.join("AGENTS.md");
        let broken = "<!-- coterm-at:managed-block v1 -->\nno end marker\n";
        fs::write(&agents, broken).unwrap();
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::Unchanged
        );
        assert_eq!(fs::read_to_string(&agents).unwrap(), broken);
    }

    #[test]
    fn agent_setup_coterm_at_block_refuses_template_without_marker() {
        let fixture = fixture();
        fs::write(fixture.template_dir.join("agents-block.md"), "no marker\n").unwrap();
        assert_eq!(
            ensure_coterm_at_codex_block(&block_options(&fixture)),
            CotermAtBlockStatus::MissingTemplate
        );
        assert!(!fixture.codex_dir.join("AGENTS.md").exists());
    }

    #[test]
    fn agent_setup_coterm_at_orchestrator_runs_both_surfaces() {
        let fixture = fixture();
        let statuses = ensure_coterm_at_setup(
            &fixture.template_dir,
            Some(&fixture.claude_dir),
            Some(&fixture.codex_dir),
        );
        assert_eq!(statuses.skill, CotermAtSkillStatus::Installed);
        assert_eq!(statuses.codex_block, CotermAtBlockStatus::Written);
    }

    #[test]
    fn agent_setup_coterm_at_stamp_parsing() {
        assert_eq!(
            coterm_at_stamp_version("<!-- coterm-managed: coterm-at v7 -->\n"),
            Some(7)
        );
        assert_eq!(coterm_at_stamp_version("# no stamp\n"), None);
    }

    #[test]
    fn agent_setup_coterm_at_bundled_repo_templates_have_contract_shape() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("tools")
            .join("coterm-at");
        let skill = fs::read_to_string(repo.join("SKILL.md")).unwrap();
        assert!(coterm_at_stamp_version(&skill).is_some_and(|version| version > 0));
        assert!(skill.contains("cot who"));
        let block = fs::read_to_string(repo.join("agents-block.md")).unwrap();
        assert!(block.starts_with("<!-- coterm-at:managed-block v"));
        assert!(block.contains("<!-- /coterm-at:managed-block -->"));
    }
}
