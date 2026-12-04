use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Options for workspace-contained path access.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathPolicyOptions {
    pub roots: Vec<PathBuf>,
    /// When false, permit a non-existent leaf while checking its nearest
    /// existing ancestor for symlink escapes. The default is true.
    pub must_exist: bool,
}

impl PathPolicyOptions {
    pub fn new(roots: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        Self {
            roots: roots.into_iter().map(Into::into).collect(),
            must_exist: true,
        }
    }

    pub fn allow_missing(mut self) -> Self {
        self.must_exist = false;
        self
    }
}

/// Stable, caller-facing path policy failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathPolicyError {
    DoesNotExist,
    OutsideWorkspace,
}

impl Display for PathPolicyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DoesNotExist => formatter.write_str("Path does not exist."),
            Self::OutsideWorkspace => formatter.write_str("Path is outside the allowed workspace."),
        }
    }
}

impl Error for PathPolicyError {}

/// Expand only the current user's `~` alias, not `~other` aliases.
pub fn expand_home_alias(input_path: &str) -> PathBuf {
    let Some(home) = home::home_dir() else {
        return PathBuf::from(input_path);
    };
    if input_path == "~" {
        return home;
    }
    if let Some(suffix) = input_path
        .strip_prefix("~/")
        .or_else(|| input_path.strip_prefix("~\\"))
    {
        return home.join(suffix);
    }
    PathBuf::from(input_path)
}

/// Canonicalize an existing path into Coterm's shared path representation.
///
/// On Windows, `dunce` removes the verbatim (`\\?\`) prefix whenever the
/// equivalent non-verbatim path is safe to use. Other platforms are unchanged.
/// Canonical paths that are stored, compared, displayed, or sent to another
/// process must all pass through this helper.
pub fn canonical_path(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

async fn canonical_path_async(path: &Path) -> io::Result<PathBuf> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || canonical_path(path))
        .await
        .map_err(io::Error::other)?
}

/// Canonicalize an existing path without applying workspace containment.
///
/// This is only for local, user-initiated OS integration. Reads that can be
/// reached remotely must use [`assert_allowed_path`] instead.
pub async fn assert_existing_path(input_path: &str) -> Result<PathBuf, PathPolicyError> {
    let absolute = resolve_path(Path::new(&expand_home_alias(input_path)))
        .map_err(|_| PathPolicyError::DoesNotExist)?;
    canonical_path_async(&absolute)
        .await
        .map_err(|_| PathPolicyError::DoesNotExist)
}

/// Resolve a path and enforce lexical and canonical workspace containment.
pub async fn assert_allowed_path(
    input_path: &str,
    options: &PathPolicyOptions,
) -> Result<PathBuf, PathPolicyError> {
    let absolute = resolve_path(Path::new(&expand_home_alias(input_path)))
        .map_err(|_| PathPolicyError::DoesNotExist)?;
    let lexical_roots = options
        .roots
        .iter()
        .map(|root| resolve_path(root))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|_| PathPolicyError::DoesNotExist)?;
    let mut resolved_roots = Vec::with_capacity(lexical_roots.len());
    for root in &lexical_roots {
        resolved_roots.push(
            canonical_path_async(root)
                .await
                .unwrap_or_else(|_| dunce::simplified(root).to_path_buf()),
        );
    }

    if options.must_exist {
        let candidate = canonical_path_async(&absolute)
            .await
            .map_err(|_| PathPolicyError::DoesNotExist)?;
        if !resolved_roots
            .iter()
            .any(|root| is_inside(&candidate, root))
        {
            return Err(PathPolicyError::OutsideWorkspace);
        }
        return Ok(candidate);
    }

    // For a missing candidate, first check the requested absolute path against
    // the requested roots. This retains valid lexical paths below symlink roots.
    if !lexical_roots.iter().any(|root| is_inside(&absolute, root)) {
        return Err(PathPolicyError::OutsideWorkspace);
    }

    let mut ancestor = absolute.clone();
    while tokio::fs::symlink_metadata(&ancestor).await.is_err() {
        let Some(parent) = ancestor.parent() else {
            return Err(PathPolicyError::DoesNotExist);
        };
        if parent == ancestor {
            return Err(PathPolicyError::DoesNotExist);
        }
        ancestor = parent.to_path_buf();
    }

    let ancestor_real = canonical_path_async(&ancestor)
        .await
        .map_err(|_| PathPolicyError::DoesNotExist)?;
    if !resolved_roots
        .iter()
        .any(|root| is_inside(&ancestor_real, root))
    {
        return Err(PathPolicyError::OutsideWorkspace);
    }
    Ok(absolute)
}

fn is_inside(candidate: &Path, root: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Produce an absolute, lexically normalized path without resolving symlinks.
fn resolve_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::{
        PathPolicyError, PathPolicyOptions, assert_allowed_path, assert_existing_path,
        canonical_path, expand_home_alias,
    };

    fn path(path: &Path) -> &str {
        path.to_str().expect("test path must be valid UTF-8")
    }

    #[cfg(unix)]
    fn directory_link(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).expect("symlink");
        true
    }

    #[cfg(windows)]
    fn directory_link(target: &Path, link: &Path) -> bool {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => true,
            Err(symlink_error) => {
                // Directory junctions exercise the same canonical-containment
                // checks without requiring Developer Mode or SeCreateSymbolicLinkPrivilege.
                match std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                {
                    Ok(output) if output.status.success() => true,
                    Ok(output) => {
                        eprintln!(
                            "skipping Windows directory-link test: symlink_dir failed ({symlink_error}); mklink /J failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                        false
                    }
                    Err(junction_error) => {
                        eprintln!(
                            "skipping Windows directory-link test: symlink_dir failed ({symlink_error}); mklink /J could not run: {junction_error}"
                        );
                        false
                    }
                }
            }
        }
    }

    #[test]
    fn canonical_paths_use_the_shared_non_verbatim_representation() {
        let root = TempDir::new().expect("tempdir");
        let canonical = canonical_path(root.path()).expect("canonical path");
        let standard = std::fs::canonicalize(root.path()).expect("standard canonical path");
        let expected = dunce::simplified(&standard);
        assert_eq!(canonical, expected);
        assert!(
            !canonical.to_string_lossy().starts_with(r"\\?\"),
            "ordinary Windows paths must not use the verbatim prefix: {canonical:?}"
        );
    }

    #[test]
    fn expands_only_the_current_home_alias() {
        let home = home::home_dir().expect("test environment must have a home directory");
        assert_eq!(expand_home_alias("~"), home);
        assert_eq!(expand_home_alias("~/notes/a.md"), home.join("notes/a.md"));
        assert_eq!(
            expand_home_alias("~\\notes\\a.md"),
            home.join("notes\\a.md")
        );
        for unchanged in ["D:\\a\\b.ts", "\\\\nas\\share\\x", "~other/x", "rel/x.md"] {
            assert_eq!(expand_home_alias(unchanged), PathBuf::from(unchanged));
        }
    }

    #[tokio::test]
    async fn allows_existing_workspace_children_and_rejects_parent_traversal() {
        let root = TempDir::new().expect("tempdir");
        let child = root.path().join("project/src");
        tokio::fs::create_dir_all(&child).await.expect("child");

        let resolved = assert_allowed_path(path(&child), &PathPolicyOptions::new([root.path()]))
            .await
            .expect("workspace child must be allowed");
        assert_eq!(resolved, canonical_path(&child).unwrap());

        let error = assert_allowed_path(path(root.path()), &PathPolicyOptions::new([&child]))
            .await
            .expect_err("workspace parent must be rejected");
        assert_eq!(error, PathPolicyError::OutsideWorkspace);
    }

    #[tokio::test]
    async fn existing_paths_accept_symlink_roots_and_canonical_aliases() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("target/workspace");
        tokio::fs::create_dir_all(&workspace)
            .await
            .expect("workspace");
        let linked_root = sandbox.path().join("linked-root");
        if !directory_link(&sandbox.path().join("target"), &linked_root) {
            return;
        }

        let linked_workspace = linked_root.join("workspace");
        let canonical = canonical_path(&workspace).unwrap();
        for candidate in [&linked_workspace, &canonical] {
            assert_eq!(
                assert_allowed_path(
                    path(candidate),
                    &PathPolicyOptions::new([&linked_workspace])
                )
                .await
                .unwrap(),
                canonical
            );
        }
        let future = linked_workspace.join("future");
        assert_eq!(
            assert_allowed_path(
                path(&future),
                &PathPolicyOptions::new([&linked_workspace]).allow_missing()
            )
            .await
            .unwrap(),
            future
        );
    }

    #[tokio::test]
    async fn rejects_existing_symlink_escape_even_inside_a_symlink_root() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("target/workspace");
        let outside = sandbox.path().join("outside");
        tokio::fs::create_dir_all(&workspace)
            .await
            .expect("workspace");
        tokio::fs::create_dir(&outside).await.expect("outside");
        let linked_root = sandbox.path().join("linked-root");
        if !directory_link(&sandbox.path().join("target"), &linked_root)
            || !directory_link(&outside, &workspace.join("escape"))
        {
            return;
        }

        let error = assert_allowed_path(
            path(&linked_root.join("workspace/escape")),
            &PathPolicyOptions::new([&linked_root.join("workspace")]),
        )
        .await
        .expect_err("symlink escape must be rejected");
        assert_eq!(error, PathPolicyError::OutsideWorkspace);
    }

    #[tokio::test]
    async fn missing_leaf_requires_containment_and_an_existing_safe_ancestor() {
        let root = TempDir::new().expect("tempdir");
        let child = root.path().join("does/not/exist/yet");
        assert_eq!(
            assert_allowed_path(
                path(&child),
                &PathPolicyOptions::new([root.path()]).allow_missing()
            )
            .await
            .unwrap(),
            child
        );

        let escape = root.path().join("../evil").to_string_lossy().into_owned();
        assert_eq!(
            assert_allowed_path(
                &escape,
                &PathPolicyOptions::new([root.path()]).allow_missing()
            )
            .await,
            Err(PathPolicyError::OutsideWorkspace)
        );
        assert_eq!(
            assert_allowed_path(&escape, &PathPolicyOptions::new([root.path()])).await,
            Err(PathPolicyError::DoesNotExist)
        );

        let missing = root.path().join("missing");
        assert_eq!(
            assert_allowed_path(path(&missing), &PathPolicyOptions::new([root.path()])).await,
            Err(PathPolicyError::DoesNotExist)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_leaf_below_an_escaping_symlink_is_rejected() {
        let root = TempDir::new().expect("tempdir");
        let outside = TempDir::new().expect("tempdir");
        let link = root.path().join("escape-link");
        std::os::unix::fs::symlink(outside.path(), &link).expect("symlink");

        assert_eq!(
            assert_allowed_path(
                path(&link.join("future")),
                &PathPolicyOptions::new([root.path()]).allow_missing()
            )
            .await,
            Err(PathPolicyError::OutsideWorkspace)
        );
    }

    #[tokio::test]
    async fn existing_path_helper_has_no_containment_check_but_requires_existence() {
        let root = TempDir::new().expect("tempdir");
        assert_eq!(
            assert_existing_path(path(root.path())).await.unwrap(),
            canonical_path(root.path()).unwrap()
        );
        assert_eq!(
            assert_existing_path(path(&root.path().join("definitely-not-here"))).await,
            Err(PathPolicyError::DoesNotExist)
        );
    }
}
