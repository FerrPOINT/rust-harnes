//! The one derivation of the sandbox policy a run in an execution
//! environment carries, from the policy this host resolved for the same call
//! (port of `packages/sandbox/sandbox/src/remote-policy.ts`).

use std::path::PathBuf;

use crate::{SandboxExecutionPolicy, SandboxMode};

/// The policy to pass as an environment run's `sandbox`, derived from the
/// policy resolved on this host (TS `remoteSandboxPolicy`).
///
/// The mode is the resolved one unchanged: the target machine enforces the
/// same file effects, fencing a run's own writes and refusing a command it
/// cannot confine instead of running it unconfined. The workspace root
/// becomes the root ON THAT MACHINE — the call's directory there, else the
/// machine's default directory — because every path the target compares is a
/// path there; the resolved local root names a directory that may not exist
/// on the other side.
///
/// Two fields do not travel. `additional_writable_roots` are this host's
/// directories, granted by a local plugin, and no directory on the target
/// machine corresponds to them, so granting them there would widen the run
/// to paths the caller never named. `session_id` is a local session identity
/// the target has no state under.
///
/// No policy is sent when the composition mounts none, and none for
/// `danger-full-access` on a call that names no directory: an absent policy
/// already means the access that mode grants, so the default directory is
/// not looked up.
pub async fn remote_sandbox_policy<F, Fut>(
    policy: Option<&SandboxExecutionPolicy>,
    directory: Option<PathBuf>,
    default_directory: F,
) -> Option<SandboxExecutionPolicy>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = PathBuf>,
{
    let policy = policy?;
    if let Some(directory) = directory {
        return Some(SandboxExecutionPolicy {
            mode: policy.mode,
            workspace_root: directory,
            additional_writable_roots: None,
            session_id: None,
        });
    }
    if policy.mode == SandboxMode::DangerFullAccess {
        return None;
    }
    Some(SandboxExecutionPolicy {
        mode: policy.mode,
        workspace_root: default_directory().await,
        additional_writable_roots: None,
        session_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxMode as Mode;

    fn policy(mode: Mode) -> SandboxExecutionPolicy {
        SandboxExecutionPolicy {
            mode,
            workspace_root: PathBuf::from("/local/ws"),
            additional_writable_roots: Some(vec![PathBuf::from("/local/extra")]),
            session_id: Some(dsh_protocol::ids::SessionId::new("sess-1")),
        }
    }

    #[tokio::test]
    async fn no_policy_sends_none() {
        assert_eq!(
            remote_sandbox_policy(None, None, || async { unreachable_path() }).await,
            None
        );
    }

    fn unreachable_path() -> PathBuf {
        panic!("the default directory is not looked up")
    }

    #[tokio::test]
    async fn a_named_directory_becomes_the_remote_root_without_local_grants() {
        let local = policy(Mode::WorkspaceWrite);
        let remote =
            remote_sandbox_policy(Some(&local), Some(PathBuf::from("/remote/dir")), || async {
                unreachable_path()
            })
            .await
            .expect("policy");
        assert_eq!(
            remote,
            SandboxExecutionPolicy {
                mode: Mode::WorkspaceWrite,
                workspace_root: PathBuf::from("/remote/dir"),
                additional_writable_roots: None,
                session_id: None,
            }
        );
    }

    #[tokio::test]
    async fn danger_full_access_without_a_directory_sends_none() {
        let local = policy(Mode::DangerFullAccess);
        assert_eq!(
            remote_sandbox_policy(Some(&local), None, || async { unreachable_path() }).await,
            None
        );
    }

    #[tokio::test]
    async fn a_confined_mode_without_a_directory_uses_the_remote_default() {
        let local = policy(Mode::ReadOnly);
        let remote = remote_sandbox_policy(Some(&local), None, || async {
            PathBuf::from("/remote/default")
        })
        .await
        .expect("policy");
        assert_eq!(remote.mode, Mode::ReadOnly);
        assert_eq!(remote.workspace_root, PathBuf::from("/remote/default"));
        assert_eq!(remote.additional_writable_roots, None);
        assert_eq!(remote.session_id, None);
    }
}
