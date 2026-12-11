//! The workspace boundary: one root every tool path resolves against.
//!
//! Paths are lexically normalized absolute paths, as `path.resolve` produces
//! them in TS; symlinks are not resolved for display (TS `processPath` does
//! not canonicalize either). Resolution joins a relative path against the
//! root and normalizes; a normalized result outside the root fails loudly
//! with [`FsError::OutsideRoot`] — there is no fallback base.

use std::path::{Component, Path, PathBuf};

use crate::error::FsError;

/// A resolved target: the absolute filesystem path and the model-facing
/// display path (forward-slash separators, matching the TS POSIX corpus).
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    /// Absolute path used for I/O.
    pub absolute: PathBuf,
    /// Display path reported in results and errors.
    pub display: String,
}

/// The workspace root all five tools share.
#[derive(Debug, Clone)]
pub struct WorkspacePolicy {
    root: PathBuf,
    root_display: String,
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
        if !canonical.is_dir() {
            return Err(FsError::Io {
                verb: "resolve",
                path: root.to_string_lossy().into_owned(),
                detail: "workspace root is not a directory".to_string(),
            });
        }
        Ok(Self {
            root_display: display_of(&canonical),
            root: canonical,
        })
    }

    /// The canonical root used as the display base (`{{cwd}}` in the golden
    /// corpus).
    pub fn root_display(&self) -> &str {
        &self.root_display
    }

    /// The canonical root as a filesystem path (the walk base of the search
    /// tools).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a model-supplied path against the root and enforce the
    /// boundary. An absolute input wins over the root (as `path.resolve`
    /// does); the normalized result must stay inside the root.
    pub fn resolve(&self, path: &str) -> Result<ResolvedTarget, FsError> {
        let candidate = Path::new(path);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };
        let normalized = normalize(&joined);
        if !normalized.starts_with(&self.root) {
            return Err(FsError::OutsideRoot {
                path: display_of(&normalized),
                root: self.root_display.clone(),
            });
        }
        let display = match normalized.strip_prefix(&self.root) {
            Ok(relative) if relative.as_os_str().is_empty() => self.root_display.clone(),
            Ok(relative) => format!("{}/{}", self.root_display, display_of(relative)),
            Err(_) => display_of(&normalized),
        };
        Ok(ResolvedTarget {
            absolute: normalized,
            display,
        })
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
