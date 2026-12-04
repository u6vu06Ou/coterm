//! Existing-directory defaults for native workspace pickers/onboarding.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DefaultWorkspaceOptions {
    pub configured: Option<PathBuf>,
    pub candidates: Vec<PathBuf>,
    pub fallbacks: Vec<PathBuf>,
}

pub fn resolve_default_workspace_path(options: &DefaultWorkspaceOptions) -> PathBuf {
    resolve_default_workspace_path_with(options, |path| path.is_dir())
}

pub fn resolve_default_workspace_path_with(
    options: &DefaultWorkspaceOptions,
    directory_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let ordered = options
        .configured
        .iter()
        .chain(options.candidates.iter())
        .chain(options.fallbacks.iter())
        .filter(|path| !path.as_os_str().is_empty());
    for path in ordered {
        if directory_exists(path) {
            return path.clone();
        }
    }
    options.fallbacks.last().cloned().unwrap_or_default()
}

pub fn platform_workspace_fallbacks() -> Vec<PathBuf> {
    let Some(home) = home::home_dir() else {
        return Vec::new();
    };
    vec![home.join("Documents"), home]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_session_defaults_use_first_existing_path_then_last_fallback() {
        let options = DefaultWorkspaceOptions {
            configured: Some(PathBuf::from("stale-config")),
            candidates: vec![
                PathBuf::from("missing-project"),
                PathBuf::from("live-project"),
            ],
            fallbacks: vec![PathBuf::from("Documents"), PathBuf::from("home")],
        };
        assert_eq!(
            resolve_default_workspace_path_with(&options, |path| path == Path::new("live-project")),
            PathBuf::from("live-project")
        );
        assert_eq!(
            resolve_default_workspace_path_with(&options, |_| false),
            PathBuf::from("home")
        );
        assert_eq!(
            resolve_default_workspace_path_with(&options, |path| path == Path::new("stale-config")),
            PathBuf::from("stale-config")
        );
    }
}
