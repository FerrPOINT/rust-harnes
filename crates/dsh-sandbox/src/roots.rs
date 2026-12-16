//! The writable-root derivation shared by every enforcement dialect that
//! expresses a mode as a canonical allow-list (port of
//! `packages/sandbox/sandbox/src/roots.ts`): `workspace-write` means "the
//! workspace root, explicit extra directories, and platform temp areas", and
//! this module is that meaning's one home.

use std::path::{Component, Path, PathBuf};

use crate::error::SandboxError;
use crate::{SandboxExecutionPolicy, SandboxMode};

/// Resolve a granted root to the path the enforcement layer actually
/// compares: canonical (symlinks resolved), because the enforcement dialects
/// match resolved paths — `/tmp` IS `/private/tmp` on darwin, and an
/// as-spelled grant would match nothing. Returns the spelling as-is when
/// resolution fails (a missing root matches nothing until it exists — the
/// conservative outcome; inventing a fallback would grant a path the caller
/// never named).
pub fn canonical_path(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The lexical form of a spelled path: `.` collapsed, `..` resolved
/// textually against preceding components (clamped at the root), matching
/// Node's `path.resolve` normalization. No filesystem access.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve an existing directory grant, rejecting aliases that differ under
/// the host's path comparison (TS `additionalRoot`).
fn additional_root(path: &Path) -> Result<PathBuf, SandboxError> {
    let physical = std::fs::canonicalize(path).map_err(|error| {
        SandboxError::invalid_root(
            path.display().to_string(),
            format!("cannot read the directory: {error}"),
            "additional writable directory",
        )
    })?;
    if !physical.is_dir() {
        return Err(SandboxError::invalid_root(
            path.display().to_string(),
            "expected an existing directory",
            "additional writable directory",
        ));
    }
    if normalize_lexical(path) != physical {
        return Err(SandboxError::invalid_root(
            path.display().to_string(),
            format!(
                "use the physical directory path {}; symlinked grants are not supported",
                crate::error::json_string(&physical.display().to_string())
            ),
            "additional writable directory",
        ));
    }
    Ok(physical)
}

/// Append `item` when not already present (the TS `new Set` dedup: first
/// occurrence wins, order preserved).
fn push_dedup(list: &mut Vec<PathBuf>, item: PathBuf) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// The workspace-owned writable roots — the policy's workspace root plus its
/// explicit extra directories, as a canonical, deduplicated allow-list (TS
/// `workspaceWritableRoots`). This derivation is separate from each backend's
/// platform temp policy; see [`writable_roots`].
///
/// Returns an empty list under `read-only`.
///
/// # Errors
///
/// `SANDBOX_INVALID_ROOT` when an extra root cannot be inspected, is not a
/// directory, or uses a symlink.
pub fn workspace_writable_roots(
    policy: &SandboxExecutionPolicy,
) -> Result<Vec<PathBuf>, SandboxError> {
    if policy.mode != SandboxMode::WorkspaceWrite {
        return Ok(Vec::new());
    }
    let mut roots = vec![canonical_path(&policy.workspace_root)];
    for root in policy.additional_writable_roots.as_deref().unwrap_or(&[]) {
        push_dedup(&mut roots, additional_root(root)?);
    }
    Ok(roots)
}

/// The roots one confined execution may WRITE under — the mode's meaning as
/// a canonical, deduplicated allow-list (TS `writableRoots`). `read-only`
/// allows nothing; `workspace-write` allows the policy's workspace root, its
/// explicit extra directories, the host `/tmp`, and the per-user platform
/// temp dir (the real temp area for mkstemp-family tools; omitting it would
/// deny what the mode promises).
///
/// # Errors
///
/// `SANDBOX_INVALID_ROOT` when an extra root cannot be inspected, is not a
/// directory, or uses a symlink.
pub fn writable_roots(policy: &SandboxExecutionPolicy) -> Result<Vec<PathBuf>, SandboxError> {
    if policy.mode != SandboxMode::WorkspaceWrite {
        return Ok(Vec::new());
    }
    let mut roots = workspace_writable_roots(policy)?;
    push_dedup(&mut roots, canonical_path("/tmp"));
    push_dedup(&mut roots, canonical_path(std::env::temp_dir()));
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(
        mode: SandboxMode,
        workspace_root: &Path,
        additional: Option<Vec<PathBuf>>,
    ) -> SandboxExecutionPolicy {
        SandboxExecutionPolicy {
            mode,
            workspace_root: workspace_root.to_path_buf(),
            additional_writable_roots: additional,
            session_id: None,
        }
    }

    #[test]
    fn canonical_path_resolves_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            canonical_path(dir.path()),
            std::fs::canonicalize(dir.path()).expect("canonical")
        );
    }

    #[test]
    fn canonical_path_keeps_the_spelling_when_unresolvable() {
        let missing = Path::new("/does/not/exist/anywhere-xyz");
        assert_eq!(canonical_path(missing), missing);
    }

    #[test]
    fn workspace_write_grants_only_the_workspace_without_extra_roots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let roots =
            workspace_writable_roots(&policy(SandboxMode::WorkspaceWrite, dir.path(), None))
                .expect("roots");
        assert_eq!(
            roots,
            vec![std::fs::canonicalize(dir.path()).expect("canonical")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_write_deduplicates_physical_extras_and_rejects_symlink_aliases() {
        let ws = tempfile::tempdir().expect("ws");
        let extra = tempfile::tempdir().expect("extra");
        let extra_physical = std::fs::canonicalize(extra.path()).expect("canonical");
        let alias = ws.path().join("alias");
        std::os::unix::fs::symlink(&extra_physical, &alias).expect("symlink");

        let grants = workspace_writable_roots(&policy(
            SandboxMode::WorkspaceWrite,
            ws.path(),
            Some(vec![extra_physical.clone(), extra_physical.clone()]),
        ))
        .expect("roots");
        assert_eq!(
            grants,
            vec![
                std::fs::canonicalize(ws.path()).expect("canonical"),
                extra_physical
            ]
        );

        let error = workspace_writable_roots(&policy(
            SandboxMode::WorkspaceWrite,
            ws.path(),
            Some(vec![alias]),
        ))
        .expect_err("symlink alias is rejected");
        assert_eq!(error.code(), crate::error::SANDBOX_INVALID_ROOT);
        assert!(
            error
                .to_string()
                .contains("use the physical directory path")
        );
    }

    #[test]
    fn invalid_extra_roots_are_rejected_and_rechecked_on_each_call() {
        let ws = tempfile::tempdir().expect("ws");
        let file = ws.path().join("file.txt");
        std::fs::write(&file, "file").expect("write");
        let extra = ws.path().join("extra");
        for path in [file.clone(), file.join("child"), extra.clone()] {
            let error = workspace_writable_roots(&policy(
                SandboxMode::WorkspaceWrite,
                ws.path(),
                Some(vec![path]),
            ))
            .expect_err("invalid root is rejected");
            assert_eq!(error.code(), crate::error::SANDBOX_INVALID_ROOT);
            assert!(
                error
                    .to_string()
                    .starts_with("Invalid additional writable directory")
            );
        }
        std::fs::create_dir(&extra).expect("mkdir");
        let grants = workspace_writable_roots(&policy(
            SandboxMode::WorkspaceWrite,
            ws.path(),
            Some(vec![extra.clone()]),
        ))
        .expect("roots after creation");
        assert_eq!(grants.len(), 2);
        std::fs::remove_dir(&extra).expect("rmdir");
        let error = workspace_writable_roots(&policy(
            SandboxMode::WorkspaceWrite,
            ws.path(),
            Some(vec![extra]),
        ))
        .expect_err("removed root fails again");
        assert!(error.to_string().contains("cannot read the directory"));
    }

    #[test]
    fn read_only_grants_nothing_even_with_extra_roots() {
        let extra = vec![PathBuf::from("/extra")];
        assert_eq!(
            workspace_writable_roots(&policy(
                SandboxMode::ReadOnly,
                Path::new("/ws"),
                Some(extra.clone())
            ))
            .expect("roots"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            writable_roots(&policy(
                SandboxMode::ReadOnly,
                Path::new("/ws"),
                Some(extra)
            ))
            .expect("roots"),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn writable_roots_add_the_platform_temp_areas_canonical_and_deduplicated() {
        let ws = tempfile::tempdir().expect("ws");
        let roots =
            writable_roots(&policy(SandboxMode::WorkspaceWrite, ws.path(), None)).expect("roots");
        assert!(roots.contains(&std::fs::canonicalize(ws.path()).expect("canonical")));
        assert!(roots.contains(&canonical_path("/tmp")));
        assert!(
            roots.contains(&std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp"))
        );
        let unique: std::collections::BTreeSet<_> = roots.iter().collect();
        assert_eq!(
            unique.len(),
            roots.len(),
            "deduplicated after canonicalization"
        );
    }

    #[test]
    fn writable_roots_include_an_explicit_extra_directory_beside_temp_areas() {
        let ws = tempfile::tempdir().expect("ws");
        let extra = tempfile::tempdir().expect("extra");
        let extra_physical = std::fs::canonicalize(extra.path()).expect("canonical");
        let roots = writable_roots(&policy(
            SandboxMode::WorkspaceWrite,
            ws.path(),
            Some(vec![extra_physical.clone()]),
        ))
        .expect("roots");
        assert!(roots.contains(&extra_physical));
    }
}
