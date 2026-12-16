//! Internal Landlock and Seatbelt profile builders for the local sandbox
//! provider, plus the Bubblewrap argument builders of
//! `@deepseek-ai/dsh-util-bwrap` and the `landlock-run` CLI contract of
//! `@deepseek-ai/node-addon-system/landlock-run`
//! (`native/system/docs/cli-contract.md`).

use std::path::Path;

use crate::error::SandboxError;
use crate::policy::{ConfinedSandboxMode, RunnerFailureRule, SandboxPolicy};
use crate::roots::{workspace_writable_roots, writable_roots};

/// The distro-managed Bubblewrap executable used for both probe and launch.
pub const BWRAP_PROGRAM: &str = "/usr/bin/bwrap";

/// Case-insensitive stderr substrings produced by a file effect that the
/// bwrap profile's read-only binds deny (the `EROFS` text).
pub const BWRAP_DENIAL_SIGNATURES: [&str; 1] = ["read-only file system"];

/// The launcher binary's file name (`landlock-run`).
pub const LAUNCHER_BIN: &str = "landlock-run";

/// The exit code for every launcher-level failure (usage error, unenforcing
/// kernel, unopenable grant root, failed exec). After a successful `exec`,
/// the wrapped command may also return 125, so consumers also require a
/// matching launcher-owned fatal diagnostic to attribute launcher failure.
pub const LAUNCHER_FAILURE_EXIT: i32 = 125;

/// Bubblewrap's fatal diagnostic prefix. The rule has no exit-code gate
/// because Bubblewrap does not reserve an exit status for its own failures.
pub fn bwrap_runner_failure_rules() -> Vec<RunnerFailureRule> {
    vec![RunnerFailureRule {
        allowed_exit_codes: None,
        fatal_signatures: vec!["bwrap: ".to_string()],
        informational_lines: None,
    }]
}

/// The Landlock runner-failure rule: a versioned exit-125 plus fatal-line
/// launcher-failure contract (the partial-ABI notice line is informational).
pub fn landlock_runner_failure_rules() -> Vec<RunnerFailureRule> {
    vec![RunnerFailureRule {
        allowed_exit_codes: Some(vec![LAUNCHER_FAILURE_EXIT]),
        fatal_signatures: vec![format!("{LAUNCHER_BIN}: ")],
        informational_lines: Some(vec![format!(
            "{LAUNCHER_BIN}: partial enforcement (older Landlock ABI)"
        )]),
    }]
}

/// The Seatbelt runner-failure rule: `sandbox-exec` publishes no
/// launcher-failure status, so the backend stays signature-only.
pub fn seatbelt_runner_failure_rules() -> Vec<RunnerFailureRule> {
    vec![RunnerFailureRule {
        allowed_exit_codes: None,
        fatal_signatures: vec!["sandbox-exec: ".to_string()],
        informational_lines: None,
    }]
}

/// Distribution-managed executables, libraries and data available to commands.
const BWRAP_SYSTEM_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib64",
    "/usr/libexec",
    "/usr/share",
    "/etc/ld.so.cache",
];

pub(super) fn bwrap_runtime_args() -> Vec<String> {
    let mut args = [
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-pid",
        "--new-session",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--perms",
        "1777",
        "--tmpfs",
        "/tmp",
    ]
    .map(str::to_owned)
    .to_vec();
    for path in BWRAP_SYSTEM_PATHS {
        args.extend(["--ro-bind-try", path, path].map(str::to_owned));
    }
    args
}

/// Build the Bubblewrap profile from an empty mount namespace. Only the
/// workspace, explicitly granted directories and distribution runtime are
/// visible. User data and runtime state outside those mounts remain hidden.
///
/// # Errors
///
/// `SANDBOX_INVALID_ROOT` for invalid, missing or reserved directory grants.
pub fn bwrap_profile_args(policy: &SandboxPolicy) -> Result<Vec<String>, SandboxError> {
    if !policy.workspace_root.is_absolute() {
        return Err(SandboxError::invalid_root(
            policy.workspace_root.display().to_string(),
            "expected an absolute directory path",
            "sandbox workspace",
        ));
    }
    let workspace = std::fs::canonicalize(&policy.workspace_root).map_err(|error| {
        SandboxError::invalid_root(
            policy.workspace_root.display().to_string(),
            format!("cannot resolve the directory: {error}"),
            "sandbox workspace",
        )
    })?;
    if workspace != policy.workspace_root {
        return Err(SandboxError::invalid_root(
            policy.workspace_root.display().to_string(),
            "expected the physical workspace directory path",
            "sandbox workspace",
        ));
    }
    let writable = policy.mode == ConfinedSandboxMode::WorkspaceWrite;
    let mut roots = if writable {
        workspace_writable_roots(&policy.execution_policy())?
    } else {
        vec![workspace.clone()]
    };
    roots.sort_by_key(|root| root.components().count());
    let mut args = bwrap_runtime_args();
    let bind = if writable { "--bind" } else { "--ro-bind" };
    for (index, root) in roots.iter().enumerate() {
        let spelling = bwrap_workspace_path(root)?;
        if !roots[..index].iter().any(|parent| root.starts_with(parent)) {
            args.extend([bind, spelling, spelling].map(str::to_owned));
        }
    }
    if !writable {
        args.extend(["--remount-ro", "/tmp"].map(str::to_owned));
    }
    args.extend(
        [
            "--remount-ro",
            "/",
            "--chdir",
            bwrap_workspace_path(&workspace)?,
        ]
        .map(str::to_owned),
    );
    Ok(args)
}

fn bwrap_workspace_path(root: &Path) -> Result<&str, SandboxError> {
    let reserved = ["/dev", "/proc", "/sys", "/run", "/etc"];
    let overlaps_system = reserved.iter().chain(BWRAP_SYSTEM_PATHS).any(|path| {
        let system = Path::new(path);
        root.starts_with(system) || system.starts_with(root)
    });
    if overlaps_system || root == Path::new("/tmp") || !root.is_dir() {
        return Err(SandboxError::invalid_root(
            root.display().to_string(),
            "expected an existing directory outside system mounts",
            "sandbox directory grant",
        ));
    }
    root.to_str().ok_or_else(|| {
        SandboxError::invalid_root(
            root.display().to_string(),
            "the directory path must be valid UTF-8",
            "sandbox directory grant",
        )
    })
}

/// Build the Bubblewrap runner invocation for one file-effect policy (TS
/// `bwrapRunnerArgv`): the `bwrap` program and [`bwrap_profile_args`], before
/// the trailing `--` separator and command argv.
///
/// # Errors
///
/// See [`bwrap_profile_args`].
pub fn bwrap_runner_argv(policy: &SandboxPolicy) -> Result<Vec<String>, SandboxError> {
    let mut argv = vec![BWRAP_PROGRAM.to_string()];
    argv.extend(bwrap_profile_args(policy)?);
    Ok(argv)
}

/// The launcher grant arguments for one set of filesystem grants (TS
/// `grantArgs`) — everything before the `--` argv separator: the
/// `--ro <path>` / `--rw <path>` argument list, read-only roots first, in the
/// caller's order.
pub fn landlock_grant_args(read_only: &[String], read_write: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    for root in read_only {
        args.push("--ro".to_string());
        args.push(root.clone());
    }
    for root in read_write {
        args.push("--rw".to_string());
        args.push(root.clone());
    }
    args
}

/// Build the Landlock launcher grants for one file-effect policy (TS
/// `landlockProfileArgs`). `/dev/null` specifically, NOT `/dev`: a
/// whole-`/dev` grant would let confined commands write real host paths
/// beneath it (`/dev/shm`) under `read-only`.
///
/// # Errors
///
/// `SANDBOX_INVALID_ROOT` when a `workspace-write` extra root cannot be
/// inspected, is not a directory, or uses a symlink.
pub fn landlock_profile_args(policy: &SandboxPolicy) -> Result<Vec<String>, SandboxError> {
    let mut read_write = vec!["/dev/null".to_string()];
    if policy.mode == ConfinedSandboxMode::WorkspaceWrite {
        read_write.push("/tmp".to_string());
        read_write.extend(
            workspace_writable_roots(&policy.execution_policy())?
                .iter()
                .map(|root| root.display().to_string()),
        );
    }
    Ok(landlock_grant_args(&["/".to_string()], &read_write))
}

/// Quote one path as an SBPL string literal.
fn sbpl_string(path: &Path) -> String {
    format!(
        "\"{}\"",
        path.display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    )
}

/// Build the sandbox-exec arguments and SBPL profile for one policy (TS
/// `seatbeltProfileArgs`). The workspace-owned writable roots (workspace plus
/// explicit extra directories) come from the shared [`writable_roots`]
/// helper (canonical, deduplicated) so the Seatbelt grant and any in-process
/// fs fence can never drift apart; the helper adds the documented Seatbelt
/// temp areas.
///
/// # Errors
///
/// `SANDBOX_INVALID_ROOT` when a `workspace-write` extra root cannot be
/// inspected, is not a directory, or uses a symlink.
pub fn seatbelt_profile_args(policy: &SandboxPolicy) -> Result<Vec<String>, SandboxError> {
    let mut forms = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(deny file-write*)".to_string(),
        format!(
            "(allow file-write* (literal {}))",
            sbpl_string(Path::new("/dev/null"))
        ),
    ];
    let roots = writable_roots(&policy.execution_policy())?;
    if !roots.is_empty() {
        let grants = roots
            .iter()
            .map(|root| format!("(subpath {})", sbpl_string(root)))
            .collect::<Vec<_>>()
            .join(" ");
        forms.push(format!("(allow file-write* {grants})"));
    }
    Ok(vec!["-p".to_string(), forms.join(" ")])
}

/// The workspace root every dialect's probe policy confines (`/`).
pub(crate) fn probe_policy() -> SandboxPolicy {
    SandboxPolicy {
        mode: ConfinedSandboxMode::ReadOnly,
        workspace_root: std::path::PathBuf::from("/"),
        additional_writable_roots: None,
        session_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ConfinedSandboxMode as Mode;
    use crate::roots::canonical_path;

    fn policy(mode: Mode, workspace_root: &str, additional: Option<Vec<String>>) -> SandboxPolicy {
        SandboxPolicy {
            mode,
            workspace_root: std::path::PathBuf::from(workspace_root),
            additional_writable_roots: additional
                .map(|roots| roots.into_iter().map(std::path::PathBuf::from).collect()),
            session_id: None,
        }
    }

    /// The seatbelt read-only profile — every seatbelt profile starts with
    /// these forms.
    const SEATBELT_RO_PROFILE: &str = "(version 1) (allow default) (deny file-write*) (allow file-write* (literal \"/dev/null\"))";

    #[test]
    fn landlock_read_only_grants_a_readable_tree_and_a_writable_dev_null() {
        assert_eq!(
            landlock_profile_args(&policy(Mode::ReadOnly, "/ws", None)).expect("profile"),
            ["--ro", "/", "--rw", "/dev/null"]
        );
    }

    #[test]
    fn landlock_workspace_write_adds_the_host_tmp_and_the_workspace_root() {
        assert_eq!(
            landlock_profile_args(&policy(Mode::WorkspaceWrite, "/ws", None)).expect("profile"),
            [
                "--ro",
                "/",
                "--rw",
                "/dev/null",
                "--rw",
                "/tmp",
                "--rw",
                "/ws"
            ]
        );
    }

    #[test]
    fn landlock_workspace_write_adds_each_explicit_extra_root() {
        let ws = tempfile::tempdir().expect("ws");
        let extra = tempfile::tempdir().expect("extra");
        let extra_physical = std::fs::canonicalize(extra.path()).expect("canonical");
        let args = landlock_profile_args(&SandboxPolicy {
            mode: Mode::WorkspaceWrite,
            workspace_root: ws.path().to_path_buf(),
            additional_writable_roots: Some(vec![extra_physical.clone()]),
            session_id: None,
        })
        .expect("profile");
        assert_eq!(
            args,
            [
                "--ro".to_string(),
                "/".to_string(),
                "--rw".to_string(),
                "/dev/null".to_string(),
                "--rw".to_string(),
                "/tmp".to_string(),
                "--rw".to_string(),
                std::fs::canonicalize(ws.path())
                    .expect("canonical")
                    .display()
                    .to_string(),
                "--rw".to_string(),
                extra_physical.display().to_string(),
            ]
        );
    }

    #[test]
    fn read_only_ignores_extra_roots_in_every_dialect() {
        let ws = tempfile::tempdir().expect("ws");
        let workspace = ws.path().to_str().expect("workspace path");
        let policy = policy(Mode::ReadOnly, workspace, Some(vec!["/extra".to_string()]));
        assert_eq!(
            landlock_profile_args(&policy).expect("profile"),
            ["--ro", "/", "--rw", "/dev/null"]
        );
        assert_eq!(
            seatbelt_profile_args(&policy).expect("profile"),
            ["-p", SEATBELT_RO_PROFILE]
        );
        let profile = bwrap_profile_args(&policy).expect("profile");
        assert!(
            profile
                .windows(3)
                .any(|args| args == ["--ro-bind", workspace, workspace])
        );
        assert!(
            profile
                .windows(2)
                .any(|args| args == ["--remount-ro", "/tmp"])
        );
        assert!(!profile.iter().any(|arg| arg == "/extra"));
        assert!(
            !profile
                .windows(3)
                .any(|args| args == ["--ro-bind", "/", "/"])
        );
    }

    #[test]
    fn seatbelt_workspace_write_grants_canonical_roots_and_temp_areas() {
        // `/ws` does not exist, so it is granted as spelled (the
        // canonicalization fallback); `/tmp` and the user temp dir exist
        // everywhere and are granted CANONICALIZED — Seatbelt matches
        // resolved paths (`/tmp` IS `/private/tmp` on macOS), and both
        // collapse to one grant on hosts where they resolve to the same
        // directory.
        let mut roots = vec!["/ws".to_string()];
        for temp in [canonical_path("/tmp"), canonical_path(std::env::temp_dir())] {
            let spelling = temp.display().to_string();
            if !roots.contains(&spelling) {
                roots.push(spelling);
            }
        }
        let allow = format!(
            "(allow file-write* {})",
            roots
                .iter()
                .map(|root| format!("(subpath \"{root}\")"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(
            seatbelt_profile_args(&policy(Mode::WorkspaceWrite, "/ws", None)).expect("profile"),
            ["-p".to_string(), format!("{SEATBELT_RO_PROFILE} {allow}")]
        );
    }

    #[test]
    fn seatbelt_workspace_write_grants_every_explicit_extra_root() {
        let ws = tempfile::tempdir().expect("ws");
        let extra = tempfile::tempdir().expect("extra");
        let extra_physical = std::fs::canonicalize(extra.path()).expect("canonical");
        let args = seatbelt_profile_args(&SandboxPolicy {
            mode: Mode::WorkspaceWrite,
            workspace_root: ws.path().to_path_buf(),
            additional_writable_roots: Some(vec![extra_physical.clone()]),
            session_id: None,
        })
        .expect("profile");
        assert!(args[1].contains(&format!("(subpath \"{}\")", extra_physical.display())));
    }

    #[test]
    fn seatbelt_dedups_a_workspace_root_that_already_is_the_temp_dir() {
        let temp = std::env::temp_dir();
        let args = seatbelt_profile_args(&SandboxPolicy {
            mode: Mode::WorkspaceWrite,
            workspace_root: temp.clone(),
            additional_writable_roots: None,
            session_id: None,
        })
        .expect("profile");
        let grant = format!("(subpath \"{}\")", canonical_path(&temp).display());
        assert!(args[1].contains(&grant));
        assert_eq!(args[1].matches(&grant).count(), 1);
    }

    #[test]
    fn bwrap_workspace_write_binds_each_canonical_workspace_owned_root() {
        let ws = tempfile::tempdir().expect("ws");
        let extra = tempfile::tempdir().expect("extra");
        let args = bwrap_profile_args(&SandboxPolicy {
            mode: Mode::WorkspaceWrite,
            workspace_root: ws.path().to_path_buf(),
            additional_writable_roots: Some(vec![extra.path().canonicalize().expect("extra")]),
            session_id: None,
        })
        .expect("profile");
        for dir in [ws.path(), extra.path()] {
            let canonical = dir.canonicalize().expect("canonical");
            let spelling = canonical.to_str().expect("directory path");
            assert!(
                args.windows(3)
                    .any(|bind| bind == ["--bind", spelling, spelling])
            );
        }
        assert!(args.windows(2).any(|mount| mount == ["--tmpfs", "/tmp"]));
        assert!(
            !args
                .windows(2)
                .any(|mount| mount == ["--remount-ro", "/tmp"])
        );
        assert!(args.windows(2).any(|mount| mount == ["--remount-ro", "/"]));
    }

    #[test]
    fn bubblewrap_refuses_system_roots_and_deduplicates_nested_mounts() {
        let ws = tempfile::tempdir().expect("ws");
        let child = ws.path().join("child");
        std::fs::create_dir(&child).expect("directory");
        let policy = SandboxPolicy {
            mode: Mode::WorkspaceWrite,
            workspace_root: ws.path().to_path_buf(),
            additional_writable_roots: Some(vec![child.clone()]),
            session_id: None,
        };
        let args = bwrap_profile_args(&policy).expect("nested grant");
        assert!(!args.iter().any(|arg| Path::new(arg) == child));
        for root in ["/", "/dev", "/etc", "/tmp", "/usr", "."] {
            let policy = SandboxPolicy {
                mode: Mode::ReadOnly,
                workspace_root: root.into(),
                additional_writable_roots: None,
                session_id: None,
            };
            assert_eq!(
                bwrap_profile_args(&policy).expect_err("system root").code(),
                crate::error::SANDBOX_INVALID_ROOT
            );
        }
    }

    #[test]
    fn sbpl_string_escapes_backslashes_and_quotes() {
        assert_eq!(
            sbpl_string(Path::new("/a\\b/\"c\"")),
            "\"/a\\\\b/\\\"c\\\"\""
        );
    }
}
