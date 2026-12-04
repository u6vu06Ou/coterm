//! Resolve provider CLIs without invoking a shell.
//!
//! Windows prefers the native executable shipped inside the global npm package
//! before falling back to the command name. POSIX keeps the bare name and lets
//! the OS search PATH, matching the Electron implementation.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum CliName {
    Claude,
    Codex,
    Gemini,
    Agy,
}

impl CliName {
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Gemini, Self::Agy];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Agy => "agy",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostArchitecture {
    Arm64,
    Other,
}

pub fn resolve_cli_executable(name: CliName) -> PathBuf {
    #[cfg(windows)]
    {
        if name == CliName::Agy {
            return resolve_windows_agy(
                std::env::var_os("LOCALAPPDATA").as_deref().map(Path::new),
                std::path::Path::is_file,
            );
        }
        resolve_windows_cli(
            name,
            std::env::var_os("APPDATA").as_deref().map(Path::new),
            if cfg!(target_arch = "aarch64") {
                HostArchitecture::Arm64
            } else {
                HostArchitecture::Other
            },
            std::path::Path::is_file,
        )
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(name.as_str())
    }
}

/// Explicit-input resolver keeps the Windows selection logic testable on the
/// Linux development host. The caller performs no string interpolation.
pub fn resolve_windows_cli(
    name: CliName,
    app_data: Option<&Path>,
    architecture: HostArchitecture,
    executable_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(app_data) = app_data {
        let package = app_data.join("npm").join("node_modules");
        let candidate = match name {
            CliName::Claude => Some(
                package
                    .join("@anthropic-ai")
                    .join("claude-code")
                    .join("bin")
                    .join("claude.exe"),
            ),
            CliName::Codex => {
                let (package_architecture, vendor_architecture) = match architecture {
                    HostArchitecture::Arm64 => ("arm64", "aarch64"),
                    HostArchitecture::Other => ("x64", "x86_64"),
                };
                Some(
                    package
                        .join("@openai")
                        .join("codex")
                        .join("node_modules")
                        .join("@openai")
                        .join(format!("codex-win32-{package_architecture}"))
                        .join("vendor")
                        .join(format!("{vendor_architecture}-pc-windows-msvc"))
                        .join("bin")
                        .join("codex.exe"),
                )
            }
            CliName::Gemini | CliName::Agy => None,
        };
        if let Some(candidate) = candidate.filter(|path| executable_exists(path)) {
            return candidate;
        }
    }
    PathBuf::from(format!("{}.exe", name.as_str()))
}

/// Antigravity installs beside the user's Local AppData rather than npm's
/// Roaming tree. Use the documented executable when present, otherwise let
/// Windows resolve agy.exe from PATH.
pub fn resolve_windows_agy(
    local_app_data: Option<&Path>,
    executable_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(candidate) = local_app_data
        .map(|path| path.join("agy").join("bin").join("agy.exe"))
        .filter(|path| executable_exists(path))
    {
        return candidate;
    }
    PathBuf::from("agy.exe")
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

    #[cfg(not(windows))]
    use super::resolve_cli_executable;
    use super::{CliName, HostArchitecture, resolve_windows_agy, resolve_windows_cli};

    fn existing(paths: &[PathBuf]) -> impl Fn(&Path) -> bool + '_ {
        let paths = paths.iter().cloned().collect::<BTreeSet<_>>();
        move |path| paths.contains(path)
    }

    #[test]
    fn profiles_and_detection_windows_resolves_native_claude_and_codex_packages() {
        let app_data = Path::new(r"C:\Users\test\AppData\Roaming");
        let package = app_data.join("npm").join("node_modules");
        let claude = package
            .join("@anthropic-ai")
            .join("claude-code")
            .join("bin")
            .join("claude.exe");
        let codex = package
            .join("@openai")
            .join("codex")
            .join("node_modules")
            .join("@openai")
            .join("codex-win32-arm64")
            .join("vendor")
            .join("aarch64-pc-windows-msvc")
            .join("bin")
            .join("codex.exe");
        let paths = [claude.clone(), codex.clone()];
        assert_eq!(
            resolve_windows_cli(
                CliName::Claude,
                Some(app_data),
                HostArchitecture::Other,
                existing(&paths)
            ),
            claude
        );
        assert_eq!(
            resolve_windows_cli(
                CliName::Codex,
                Some(app_data),
                HostArchitecture::Arm64,
                existing(&paths)
            ),
            codex
        );
        assert_eq!(
            resolve_windows_cli(
                CliName::Codex,
                Some(app_data),
                HostArchitecture::Other,
                existing(&paths)
            ),
            PathBuf::from("codex.exe")
        );
        assert_eq!(
            resolve_windows_cli(
                CliName::Gemini,
                Some(app_data),
                HostArchitecture::Other,
                existing(&paths)
            ),
            PathBuf::from("gemini.exe")
        );
    }

    #[test]
    fn profiles_and_detection_windows_missing_appdata_and_package_fall_back_safely() {
        for name in CliName::ALL {
            assert_eq!(
                resolve_windows_cli(name, None, HostArchitecture::Other, |_| panic!(
                    "no APPDATA lookup"
                )),
                PathBuf::from(format!("{}.exe", name.as_str()))
            );
            assert_eq!(
                resolve_windows_cli(
                    name,
                    Some(Path::new("missing")),
                    HostArchitecture::Other,
                    |_| false
                ),
                PathBuf::from(format!("{}.exe", name.as_str()))
            );
        }
    }

    #[test]
    fn profiles_and_detection_agy_prefers_local_appdata_and_falls_back_to_path() {
        let local = Path::new(r"C:\Users\test\AppData\Local");
        let agy = local.join("agy").join("bin").join("agy.exe");
        assert_eq!(
            resolve_windows_agy(Some(local), existing(std::slice::from_ref(&agy))),
            agy
        );
        assert_eq!(
            resolve_windows_agy(Some(local), |_| false),
            PathBuf::from("agy.exe")
        );
        assert_eq!(
            resolve_windows_agy(None, |_| panic!("no LOCALAPPDATA lookup")),
            PathBuf::from("agy.exe")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn profiles_and_detection_posix_uses_path_without_exe_suffix() {
        for name in CliName::ALL {
            assert_eq!(resolve_cli_executable(name), PathBuf::from(name.as_str()));
        }
    }
}
