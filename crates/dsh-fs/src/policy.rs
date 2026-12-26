//! The workspace boundary: one root every tool path resolves against.
//!
//! Display paths keep their lexical spelling. File access uses a directory
//! capability and workspace-relative paths for every operation.

use std::path::{Component, Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use crate::error::FsError;

/// A resolved target: a workspace-relative path and the model-facing
/// display path (forward-slash separators, matching the TS POSIX corpus).
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub(crate) relative: PathBuf,
    /// Display path reported in results and errors.
    pub display: String,
}

/// The workspace root all five tools share.
#[derive(Debug)]
pub struct WorkspacePolicy {
    root: PathBuf,
    root_display: String,
    pub(crate) dir: Dir,
}

/// Lexically normalize an absolute path: drop `.`, resolve `..` against
/// committed components (`..` at the root is dropped, as in Node).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Forward-slash display form of an absolute path.
pub(crate) fn display_of(path: &Path) -> String {
    let path = path
        .strip_prefix(".")
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(path);
    path.to_string_lossy().replace('\\', "/")
}

impl WorkspacePolicy {
    /// A boundary rooted at `root`. The root is canonicalized once (so `..`
    /// escapes compare against a stable base) and must exist as a directory —
    /// a misconfigured root fails loud at construction.
    pub fn new(root: &Path) -> Result<Self, FsError> {
        let canonical = std::fs::canonicalize(root).map_err(|error| FsError::Io {
            verb: "resolve",
            path: root.to_string_lossy().into_owned(),
            detail: error.to_string(),
        })?;
        let dir = Dir::open_ambient_dir(&canonical, ambient_authority())
            .map_err(|error| FsError::from_io(&error, "resolve", &display_of(root)))?;
        Ok(Self::at_root(canonical, dir))
    }

    /// Adopt the working directory in a dedicated process, which never changes cwd.
    pub(crate) fn from_current_dir() -> Result<Self, FsError> {
        let dir = Dir::open_ambient_dir(".", ambient_authority())
            .map_err(|error| FsError::from_io(&error, "resolve", "."))?;
        let root =
            std::env::current_dir().map_err(|error| FsError::from_io(&error, "resolve", "."))?;
        Ok(Self::at_root(root, dir))
    }

    fn at_root(root: PathBuf, dir: Dir) -> Self {
        Self {
            root_display: display_of(&root),
            root,
            dir,
        }
    }

    /// The canonical root used as the display base (`{{cwd}}` in the golden
    /// corpus).
    pub fn root_display(&self) -> &str {
        &self.root_display
    }

    /// The physical root bound to this workspace capability.
    pub fn canonical_root(&self) -> &Path {
        &self.root
    }

    /// The already-open capability for this policy's workspace.
    pub fn directory(&self) -> &Dir {
        &self.dir
    }

    /// Select a descendant directory through the already-open workspace.
    pub fn open_subdirectory(&self, path: &str) -> Result<Self, FsError> {
        let target = self.resolve(path)?;
        let dir = self
            .dir
            .open_dir(&target.relative)
            .map_err(|error| FsError::from_io(&error, "resolve", &target.display))?;
        Ok(Self {
            root: normalize(&self.root.join(&target.relative)),
            root_display: target.display,
            dir,
        })
    }

    /// Resolve a model-supplied path against the root and enforce the
    /// boundary. An absolute input wins over the root (as `path.resolve`
    /// does); the normalized result must stay inside the root.
    pub fn resolve(&self, path: &(impl AsRef<Path> + ?Sized)) -> Result<ResolvedTarget, FsError> {
        let candidate = path.as_ref();
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };
        let normalized = normalize(&joined);
        let relative = normalized
            .strip_prefix(&self.root)
            .map_err(|_| FsError::OutsideRoot {
                path: display_of(&normalized),
                root: self.root_display.clone(),
            })?;
        let relative = if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_owned()
        };
        Ok(ResolvedTarget {
            relative,
            display: display_of(&normalized),
        })
    }

    /// Open a regular file through the workspace capability.
    pub fn open_regular(&self, target: &ResolvedTarget) -> Result<std::fs::File, FsError> {
        let error = |source| FsError::from_io(&source, "read", &target.display);
        let not_regular = || FsError::NotRegularFile {
            verb: "read",
            path: target.display.clone(),
        };
        if !self
            .dir
            .metadata(&target.relative)
            .map_err(error)?
            .is_file()
        {
            return Err(not_regular());
        }
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt as _;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = self
            .dir
            .open_with(&target.relative, &options)
            .map_err(error)?;
        if !file.metadata().map_err(error)?.is_file() {
            return Err(not_regular());
        }
        Ok(file.into_std())
    }

    /// Map a path to the workdir-relative display form the search tools
    /// report (the TS `toWorkdirRelative`): an absolute path inside the root
    /// becomes root-relative (`rel` empty maps to `.`); relative inputs and
    /// absolute paths outside the root pass through unchanged.
    pub fn to_workdir_relative(&self, path: &str) -> String {
        let candidate = Path::new(path);
        if !candidate.is_absolute() {
            return path.to_string();
        }
        let normalized = normalize(candidate);
        match normalized.strip_prefix(&self.root) {
            Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
            Ok(relative) => display_of(relative),
            Err(_) => display_of(&normalized),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_keeps_relative_paths_inside_the_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = WorkspacePolicy::new(dir.path()).expect("policy");
        let target = policy.resolve("src/a.txt").expect("resolve");
        assert_eq!(
            target.display,
            format!("{}/src/a.txt", policy.root_display())
        );
    }

    #[test]
    fn resolve_normalizes_dot_and_dotdot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = WorkspacePolicy::new(dir.path()).expect("policy");
        let target = policy.resolve("src/./a/../b.txt").expect("resolve");
        assert_eq!(
            target.display,
            format!("{}/src/b.txt", policy.root_display())
        );
    }

    #[test]
    fn resolve_rejects_parent_escape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = WorkspacePolicy::new(dir.path()).expect("policy");
        let error = policy.resolve("../outside.txt").expect_err("escape");
        assert_eq!(error.code(), "FS_OUTSIDE_ROOT");
    }

    #[test]
    fn resolve_rejects_absolute_escape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = WorkspacePolicy::new(dir.path()).expect("policy");
        let error = policy.resolve("/etc/passwd").expect_err("escape");
        assert_eq!(error.code(), "FS_OUTSIDE_ROOT");
    }

    #[test]
    fn resolve_accepts_absolute_path_inside_the_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = WorkspacePolicy::new(dir.path()).expect("policy");
        let inside = format!("{}/a.txt", policy.root_display());
        let target = policy.resolve(&inside).expect("resolve");
        assert_eq!(target.display, inside);
    }
}
