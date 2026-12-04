//! Trusted development and packaged resources for the optional browser sidecar.
//!
//! Action input never supplies these paths. Development resolves the exact
//! Playwright package pair from the known repository root; packaging places the
//! pair inside the sidecar runtime root. Neither layout uses `NODE_PATH` or an
//! action-provided module location.

use std::path::{Path, PathBuf};

use coterm_security::canonical_path;
use serde_json::Value;

use crate::{BrowserActionErrorCode, BrowserServiceError, BrowserSidecarConfig};

pub const BROWSER_PLAYWRIGHT_VERSION: &str = "1.61.0";

#[derive(Clone, Debug)]
pub struct BrowserSidecarResources {
    runtime_root: PathBuf,
    dependency_root: PathBuf,
}

impl BrowserSidecarResources {
    pub fn new(runtime_root: impl Into<PathBuf>) -> Self {
        let runtime_root = runtime_root.into();
        Self {
            dependency_root: runtime_root.clone(),
            runtime_root,
        }
    }

    pub fn development(repository_root: impl AsRef<Path>) -> Self {
        Self {
            runtime_root: repository_root.as_ref().join("out"),
            dependency_root: repository_root.as_ref().to_path_buf(),
        }
    }

    pub fn packaged(resource_root: impl AsRef<Path>) -> Self {
        Self::new(resource_root.as_ref().join("browser"))
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub fn script_path(&self) -> PathBuf {
        self.runtime_root.join("browser-sidecar.mjs")
    }

    pub fn config(
        &self,
        node_executable: impl Into<PathBuf>,
    ) -> Result<BrowserSidecarConfig, BrowserServiceError> {
        self.validate()?;
        Ok(
            BrowserSidecarConfig::new(node_executable, self.script_path())
                .with_working_directory(&self.runtime_root),
        )
    }

    pub fn validate(&self) -> Result<(), BrowserServiceError> {
        let root = canonical_directory(&self.runtime_root)?;
        let script = canonical_file(&self.script_path())?;
        if !script.starts_with(&root) {
            return Err(unavailable());
        }

        let dependencies = canonical_directory(&self.dependency_root)?;
        let playwright = package_version(&dependencies, "playwright")?;
        let core = package_version(&dependencies, "playwright-core")?;
        if playwright != BROWSER_PLAYWRIGHT_VERSION || core != playwright {
            return Err(unavailable());
        }
        Ok(())
    }
}

fn canonical_file(path: &Path) -> Result<PathBuf, BrowserServiceError> {
    canonical_path(path)
        .ok()
        .filter(|path| path.is_file())
        .ok_or_else(unavailable)
}

fn canonical_directory(path: &Path) -> Result<PathBuf, BrowserServiceError> {
    canonical_path(path)
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(unavailable)
}

fn package_version(root: &Path, name: &str) -> Result<String, BrowserServiceError> {
    let path = canonical_file(&root.join("node_modules").join(name).join("package.json"))?;
    if !path.starts_with(root) {
        return Err(unavailable());
    }
    let bytes = std::fs::read(path).map_err(|_| unavailable())?;
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    if manifest["name"].as_str() != Some(name) {
        return Err(unavailable());
    }
    manifest["version"]
        .as_str()
        .filter(|version| !version.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(unavailable)
}

fn unavailable() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::NotEnabled,
        "Browser sidecar resources are unavailable.",
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use uuid::Uuid;

    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../target/coterm-browser-resource-tests")
                .join(Uuid::new_v4().to_string());
            fs::create_dir_all(root.join("node_modules/playwright")).unwrap();
            fs::create_dir_all(root.join("node_modules/playwright-core")).unwrap();
            fs::write(root.join("browser-sidecar.mjs"), "// fixture\n").unwrap();
            Self(root)
        }

        fn package(&self, name: &str, version: &str) {
            fs::write(
                self.0.join("node_modules").join(name).join("package.json"),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn development_and_packaged_layouts_resolve_complete_local_dependencies() {
        #[cfg(windows)]
        let roots = [
            BrowserSidecarResources::development(r"C:\application"),
            BrowserSidecarResources::packaged(r"C:\coterm\resources"),
        ];
        #[cfg(not(windows))]
        let roots = [
            BrowserSidecarResources::development("/application"),
            BrowserSidecarResources::packaged("/opt/coterm/resources"),
        ];
        for root in roots {
            assert!(
                root.runtime_root().is_absolute(),
                "test layouts must be absolute"
            );
        }
        let fixture = Fixture::new();
        fixture.package("playwright", "1.61.0");
        fixture.package("playwright-core", "1.61.0");
        let resources = BrowserSidecarResources::new(&fixture.0);
        resources.validate().unwrap();
        let config = resources.config("node").unwrap();
        assert_eq!(
            resources.script_path(),
            fixture.0.join("browser-sidecar.mjs")
        );
        drop(config);
    }

    #[test]
    fn missing_or_mismatched_resources_fail_closed_without_host_paths() {
        let fixture = Fixture::new();
        let resources = BrowserSidecarResources::new(&fixture.0);
        let error = resources.validate().unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::NotEnabled);
        assert!(
            !error
                .message
                .contains(&fixture.0.to_string_lossy().to_string())
        );

        fixture.package("playwright", "1.60.0");
        fixture.package("playwright-core", "1.60.0");
        let error = resources.validate().unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::NotEnabled);

        fixture.package("playwright", BROWSER_PLAYWRIGHT_VERSION);
        let error = resources.validate().unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::NotEnabled);

        let incomplete = BrowserSidecarResources::new(fixture.0.join("node_modules/playwright"));
        assert!(incomplete.validate().is_err());
    }
}
