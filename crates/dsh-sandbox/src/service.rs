//! The sandbox POLICY home (port of `packages/sandbox/sandbox-policy` —
//! `ctx.sandboxPolicy`): the single owner of the deployment's sandbox
//! fallbacks plus per-session resolution — the file-effect mode, the
//! `workspace-write` root, the explicit extra writable directories from
//! configuration and live-session registrations.
//!
//! Differences from the TS service, dictated by the Rust kernel's shape:
//!
//! - No Cordis plugin machinery: the service is a plain owned value.
//! - The session seam is the explicit [`SessionPolicyContext`] carried by the
//!   caller instead of the TS `Session` object: it holds the session id, the
//!   current working directory, and the mode override folded from the log
//!   ([`crate::session_mode::SandboxModeFold`]). Live-session identity — which
//!   TS keys with a `WeakMap` so grants never leak into a resumed session — is
//!   an opaque liveness token owned by the context: a resumed session is a new
//!   context, and stale grants can never resolve against it.
//! - The `sandbox:policy` system-prompt contribution is the pure
//!   [`render_policy_context`] function; wiring it into the prompt assembly is
//!   the loop integration's business.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ids::SessionId;

use crate::error::{SandboxConfigError, SandboxError, json_string};
use crate::policy::SandboxExecutionPolicy;

/// Whether a path is usable as an execution-world grant: absolute and free of
/// NUL bytes.
fn is_execution_world_path(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0)
}

/// Plugin config (TS `Config` of `sandbox-policy`): the deployment's sandbox
/// default. All optional — [`Default`] supplies the defaults (`read-only` is
/// the fail-safe default; a deployment that wants a workspace-writable agent
/// opts in explicitly). The runner choice is NOT here (it is the
/// [`crate::local::LocalSandboxProvider`]'s config), nor is any per-family
/// knob: this is the one shared policy home.
#[derive(Debug, Clone, Default)]
pub struct SandboxPolicyConfig {
    /// File-sandbox mode a session starts from (default: `read-only`).
    pub mode: Option<SandboxMode>,
    /// Absolute fallback root for agentless calls and sessions without a
    /// directory (default: the process working directory). Normal agent calls
    /// use their session's working directory instead.
    pub workspace_root: Option<PathBuf>,
    /// Extra physical absolute directories that `workspace-write` may also
    /// write under (default: none). Entries are execution-world paths: this
    /// service validates absoluteness and detaches the list, while the
    /// enforcing host rejects missing, non-directory, or symlinked paths.
    pub additional_writable_roots: Vec<PathBuf>,
}

/// Validate and detach the configured extra writable directories (TS
/// `resolveAdditionalWritableRoots`). They stay in their execution-world
/// spelling here: a local host must not canonicalize a remote path.
fn resolve_additional_writable_roots(
    roots: &[PathBuf],
) -> Result<Option<Vec<PathBuf>>, SandboxConfigError> {
    if roots.is_empty() {
        return Ok(None);
    }
    for root in roots {
        if !is_execution_world_path(root) {
            return Err(SandboxConfigError(
                "sandbox-policy: writable directories must be absolute execution-world paths without NUL bytes"
                    .to_string(),
            ));
        }
    }
    let mut detached: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !detached.contains(root) {
            detached.push(root.clone());
        }
    }
    Ok(Some(detached))
}

/// The live-session seam of the policy home: session id, current working
/// directory, and the log-folded mode override, plus the opaque liveness
/// token that keys this session's writable-root registrations.
///
/// Create one context per LIVE session (a resumed session is a new context);
/// update [`set_cwd`](SessionPolicyContext::set_cwd) and
/// [`set_mode_override`](SessionPolicyContext::set_mode_override) as the
/// session's state moves.
#[derive(Debug)]
pub struct SessionPolicyContext {
    id: SessionId,
    cwd: Option<PathBuf>,
    mode_override: Option<SandboxMode>,
    liveness: Arc<()>,
}

impl SessionPolicyContext {
    /// A context for one live session.
    pub fn new(id: SessionId) -> Self {
        Self {
            id,
            cwd: None,
            mode_override: None,
            liveness: Arc::new(()),
        }
    }

    /// The session id.
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The session's current working directory, when known.
    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// Update the session's current working directory (the TS
    /// working-directory service / header read at resolve time).
    pub fn set_cwd(&mut self, cwd: Option<PathBuf>) {
        self.cwd = cwd;
    }

    /// The session's logged mode override (the `sandboxMode` fold state).
    pub fn mode_override(&self) -> Option<SandboxMode> {
        self.mode_override
    }

    /// Update the session's logged mode override.
    pub fn set_mode_override(&mut self, mode: Option<SandboxMode>) {
        self.mode_override = mode;
    }
}

/// Inputs that select the sandbox policy for one capability call (TS
/// `SandboxPolicyRequest`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SandboxPolicyRequest<'a> {
    /// Calling session whose current workspace root supplies the boundary.
    pub session: Option<&'a SessionPolicyContext>,
    /// Explicit approved mode override, which outranks session policy.
    pub mode: Option<SandboxMode>,
}

/// One live session's registered extra writable directories.
struct SessionGrants {
    /// Liveness of the owning context; dead entries are purged.
    token: Weak<()>,
    /// Registration id → directory, in registration order (the TS `Map`).
    roots: Vec<(u64, PathBuf)>,
}

#[derive(Default)]
struct GrantsState {
    next_id: u64,
    sessions: HashMap<usize, SessionGrants>,
}

/// The RAII guard of one `registerWritableRoot` grant (the TS `ctx.effect`
/// disposer): dropping it removes exactly this registration; other grants to
/// the directory remain effective.
#[derive(Debug)]
pub struct WritableRootRegistration {
    state: Weak<Mutex<GrantsState>>,
    session_key: usize,
    registration_id: u64,
}

impl Drop for WritableRootRegistration {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(grants) = state.sessions.get_mut(&self.session_key) {
            grants.roots.retain(|(id, _)| *id != self.registration_id);
            if grants.roots.is_empty() {
                state.sessions.remove(&self.session_key);
            }
        }
    }
}

/// The sandbox-policy service (TS `SandboxPolicyService`). Owns the
/// deployment default mode, fallback workspace root, and session-scoped
/// directory grants. Tool layers call [`resolve`](Self::resolve) for each
/// execution so a session's mode and current workspace root travel together
/// to every enforcing capability.
pub struct SandboxPolicyService {
    default_mode: SandboxMode,
    workspace_root: PathBuf,
    additional_writable_roots: Option<Vec<PathBuf>>,
    grants: Arc<Mutex<GrantsState>>,
}

impl SandboxPolicyService {
    /// Mount the policy home, validating the configuration (TS constructor).
    ///
    /// # Errors
    ///
    /// [`SandboxConfigError`] when the workspace root or any extra writable
    /// directory is not an absolute execution-world path, or the process
    /// working directory cannot be resolved for the default root.
    pub fn new(config: SandboxPolicyConfig) -> Result<Self, SandboxConfigError> {
        let workspace_root = match config.workspace_root {
            Some(root) => root,
            None => std::env::current_dir().map_err(|error| {
                SandboxConfigError(format!(
                    "sandbox-policy: cannot resolve the process working directory: {error}"
                ))
            })?,
        };
        // Execution-world spelling is preserved; enforcing providers resolve
        // filesystem identity on their host.
        if !is_execution_world_path(&workspace_root) {
            return Err(SandboxConfigError(
                "sandbox-policy: workspace root must be an absolute execution-world path without NUL bytes"
                    .to_string(),
            ));
        }
        Ok(Self {
            default_mode: config.mode.unwrap_or(SandboxMode::ReadOnly),
            workspace_root,
            additional_writable_roots: resolve_additional_writable_roots(
                &config.additional_writable_roots,
            )?,
            grants: Arc::new(Mutex::new(GrantsState::default())),
        })
    }

    /// The deployment default mode — the fallback beneath a session override.
    pub fn default_mode(&self) -> SandboxMode {
        self.default_mode
    }

    /// The absolute `workspace-write` fallback root for calls without a
    /// session cwd.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// The detached extra writable directories shared by every resolved
    /// policy, or `None` for none.
    pub fn additional_writable_roots(&self) -> Option<&[PathBuf]> {
        self.additional_writable_roots.as_deref()
    }

    /// Resolve the complete policy for one capability call (TS `resolve`).
    /// An approved explicit mode outranks the session's last `sandbox/mode`
    /// event, which outranks the deployment default. A session's working
    /// directory is its workspace-write boundary. Configured extra roots and
    /// this session's active registrations are snapshotted together; existing
    /// operations and processes keep their policy.
    ///
    /// # Errors
    ///
    /// `SandboxInvalidRootError` (`SANDBOX_INVALID_ROOT`) when the session's
    /// directory is relative or contains a NUL byte.
    pub fn resolve(
        &self,
        request: &SandboxPolicyRequest,
    ) -> Result<SandboxExecutionPolicy, SandboxError> {
        let session = request.session;
        let additional_writable_roots = match session {
            None => self.additional_writable_roots.clone(),
            Some(session) => {
                let key = Arc::as_ptr(&session.liveness) as usize;
                let state = self
                    .grants
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match state.sessions.get(&key) {
                    // A stale entry whose token died belongs to a previous
                    // life of this pointer slot; it grants nothing here.
                    Some(grants) if grants.token.upgrade().is_some() => {
                        let mut merged = self.additional_writable_roots.clone().unwrap_or_default();
                        for (_, root) in &grants.roots {
                            if !merged.contains(root) {
                                merged.push(root.clone());
                            }
                        }
                        Some(merged)
                    }
                    _ => self.additional_writable_roots.clone(),
                }
            }
        };
        Ok(SandboxExecutionPolicy {
            mode: request
                .mode
                .or_else(|| session.and_then(SessionPolicyContext::mode_override))
                .unwrap_or(self.default_mode),
            workspace_root: self.session_workspace_root(session)?,
            additional_writable_roots,
            session_id: session.map(|session| session.id.clone()),
        })
    }

    /// The workspace-write boundary: the session's current directory, else
    /// the configured root.
    fn session_workspace_root(
        &self,
        session: Option<&SessionPolicyContext>,
    ) -> Result<PathBuf, SandboxError> {
        let Some(session) = session else {
            return Ok(self.workspace_root.clone());
        };
        let Some(cwd) = session.cwd() else {
            return Ok(self.workspace_root.clone());
        };
        if !is_execution_world_path(cwd) {
            return Err(SandboxError::invalid_root(
                cwd.display().to_string(),
                "the Session working directory must be an absolute execution-world path without NUL bytes",
                "sandbox workspace root",
            ));
        }
        Ok(cwd.to_path_buf())
    }

    /// Permit writes under one directory in this session's future
    /// `workspace-write` operations (TS `registerWritableRoot`). Dropping the
    /// returned guard removes only this registration; other grants to the
    /// directory remain effective. Existing operations and persistent
    /// processes retain their resolved permissions. Grants are runtime-only
    /// and must be registered again for a resumed or forked session.
    ///
    /// # Errors
    ///
    /// [`SandboxConfigError`] when the directory is relative or contains a
    /// NUL byte; no grant is installed.
    pub fn register_writable_root(
        &self,
        session: &SessionPolicyContext,
        directory: PathBuf,
    ) -> Result<WritableRootRegistration, SandboxConfigError> {
        if !is_execution_world_path(&directory) {
            return Err(SandboxConfigError(
                "sandbox-policy: writable directories must be absolute execution-world paths without NUL bytes"
                    .to_string(),
            ));
        }
        let key = Arc::as_ptr(&session.liveness) as usize;
        let mut state = self
            .grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Purge registrations of sessions whose context is gone; they can
        // never resolve, so they must not accumulate.
        state
            .sessions
            .retain(|_, grants| grants.token.upgrade().is_some());
        let registration_id = state.next_id;
        state.next_id += 1;
        let grants = state.sessions.entry(key).or_insert_with(|| SessionGrants {
            token: Arc::downgrade(&session.liveness),
            roots: Vec::new(),
        });
        grants.roots.push((registration_id, directory));
        Ok(WritableRootRegistration {
            state: Arc::downgrade(&self.grants),
            session_key: key,
            registration_id,
        })
    }
}

/// Render the policy for the runtime-context snapshot without claiming which
/// capabilities are mounted (TS `renderPolicyContext`).
pub fn render_policy_context(policy: &SandboxExecutionPolicy) -> String {
    match policy.mode {
        SandboxMode::ReadOnly => "Current DSH file policy: read-only. Any available operation \
             enforced by the DSH file sandbox cannot modify files in the standing mode. Do not \
             refuse a required modification from this policy alone: try an available tool \
             normally and follow any denial and escalation guidance it returns."
            .to_string(),
        SandboxMode::WorkspaceWrite => {
            let extra = match &policy.additional_writable_roots {
                None => String::new(),
                Some(additional) => format!(
                    " Additional writable directories: {}. On Windows, these additional grants \
                     apply to file tools only, not sandboxed processes.",
                    serde_json::Value::from(
                        additional
                            .iter()
                            .map(|root| root.display().to_string())
                            .collect::<Vec<_>>()
                    )
                ),
            };
            format!(
                "Current DSH file policy: workspace-write. Any available operation enforced by \
                 the DSH file sandbox may modify files under the session workspace: {}.{extra} \
                 Some platform temporary areas may also be writable.",
                json_string(&policy.workspace_root.display().to_string())
            )
        }
        SandboxMode::DangerFullAccess => "Current DSH file policy: danger-full-access. The DSH \
             file sandbox does not restrict file modifications by available operations."
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::SANDBOX_INVALID_ROOT;

    fn service(config: SandboxPolicyConfig) -> SandboxPolicyService {
        SandboxPolicyService::new(config).expect("config mounts")
    }

    fn session(id: &str, cwd: Option<&str>) -> SessionPolicyContext {
        let mut context = SessionPolicyContext::new(SessionId::new(id));
        context.set_cwd(cwd.map(PathBuf::from));
        context
    }

    #[test]
    fn defaults_to_read_only_under_the_process_cwd() {
        let service = service(SandboxPolicyConfig::default());
        assert_eq!(service.default_mode(), SandboxMode::ReadOnly);
        assert_eq!(
            service.workspace_root(),
            std::env::current_dir().expect("cwd")
        );
        assert_eq!(service.additional_writable_roots(), None);
    }

    #[test]
    fn preserves_an_absolute_execution_world_root_without_host_normalization() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/ws/../ws/./sub")),
            ..SandboxPolicyConfig::default()
        });
        assert_eq!(service.default_mode(), SandboxMode::WorkspaceWrite);
        assert_eq!(service.workspace_root(), Path::new("/ws/../ws/./sub"));
    }

    #[test]
    fn rejects_an_invalid_deployment_workspace_root_at_load() {
        for root in ["relative/workspace", "/invalid\0root"] {
            let Err(error) = SandboxPolicyService::new(SandboxPolicyConfig {
                workspace_root: Some(PathBuf::from(root)),
                ..SandboxPolicyConfig::default()
            }) else {
                panic!("expected an invalid workspace root");
            };
            assert_eq!(
                error.to_string(),
                "sandbox-policy: workspace root must be an absolute execution-world path without NUL bytes"
            );
        }
    }

    #[test]
    fn rejects_a_relative_additional_writable_root_at_load() {
        let Err(error) = SandboxPolicyService::new(SandboxPolicyConfig {
            additional_writable_roots: vec![PathBuf::from("relative/extra")],
            ..SandboxPolicyConfig::default()
        }) else {
            panic!("expected an invalid writable root");
        };
        assert_eq!(
            error.to_string(),
            "sandbox-policy: writable directories must be absolute execution-world paths without NUL bytes"
        );
    }

    #[test]
    fn carries_a_detached_copy_of_the_configured_extra_roots_in_execution_world_spelling() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/fallback")),
            additional_writable_roots: vec![
                PathBuf::from("/projects/shared/.git"),
                PathBuf::from("/projects/shared/../shared/worktrees"),
                PathBuf::from("/projects/shared/.git"),
            ],
        });
        assert_eq!(
            service.additional_writable_roots(),
            Some(
                [
                    PathBuf::from("/projects/shared/.git"),
                    PathBuf::from("/projects/shared/../shared/worktrees")
                ]
                .as_slice()
            )
        );
        let policy = service
            .resolve(&SandboxPolicyRequest::default())
            .expect("policy");
        assert_eq!(
            policy.additional_writable_roots,
            Some(vec![
                PathBuf::from("/projects/shared/.git"),
                PathBuf::from("/projects/shared/../shared/worktrees")
            ])
        );
    }

    #[test]
    fn resolves_the_deployment_policy_for_an_agentless_call() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/fallback")),
            ..SandboxPolicyConfig::default()
        });
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest::default())
                .expect("policy"),
            SandboxExecutionPolicy {
                mode: SandboxMode::WorkspaceWrite,
                workspace_root: PathBuf::from("/fallback"),
                additional_writable_roots: None,
                session_id: None,
            }
        );
    }

    #[test]
    fn resolves_each_session_mode_and_cwd_together_without_changing_the_fallback() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/fallback")),
            ..SandboxPolicyConfig::default()
        });
        let first = session("sess-first", Some("/projects/first"));
        let mut second = session("sess-second", Some("/projects/second"));
        second.set_mode_override(Some(SandboxMode::ReadOnly));

        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&first),
                    mode: None
                })
                .expect("policy"),
            SandboxExecutionPolicy {
                mode: SandboxMode::WorkspaceWrite,
                workspace_root: PathBuf::from("/projects/first"),
                additional_writable_roots: None,
                session_id: Some(SessionId::new("sess-first")),
            }
        );
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&second),
                    mode: None
                })
                .expect("policy")
                .mode,
            SandboxMode::ReadOnly
        );
        // An approved mode outranks the session mode while retaining its root.
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&second),
                    mode: Some(SandboxMode::DangerFullAccess)
                })
                .expect("policy"),
            SandboxExecutionPolicy {
                mode: SandboxMode::DangerFullAccess,
                workspace_root: PathBuf::from("/projects/second"),
                additional_writable_roots: None,
                session_id: Some(SessionId::new("sess-second")),
            }
        );
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest::default())
                .expect("policy")
                .mode,
            SandboxMode::WorkspaceWrite
        );
    }

    #[test]
    fn uses_the_configured_root_when_a_session_has_no_cwd() {
        let service = service(SandboxPolicyConfig {
            workspace_root: Some(PathBuf::from("/fallback")),
            ..SandboxPolicyConfig::default()
        });
        let session = session("sess-no-cwd", None);
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&session),
                    mode: None
                })
                .expect("policy")
                .workspace_root,
            PathBuf::from("/fallback")
        );
    }

    #[test]
    fn preserves_a_symlink_sensitive_session_cwd_for_its_enforcing_provider() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/fallback")),
            ..SandboxPolicyConfig::default()
        });
        let session = session("sess-symlink-parent", Some("/root/lexical/link/.."));
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&session),
                    mode: None
                })
                .expect("policy")
                .workspace_root,
            PathBuf::from("/root/lexical/link/..")
        );
    }

    #[test]
    fn rejects_a_relative_or_nul_session_cwd_with_sandbox_invalid_root() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            workspace_root: Some(PathBuf::from("/ws")),
            ..SandboxPolicyConfig::default()
        });
        let invalid = session("sess-invalid-cwd", Some("/invalid\0session"));
        let error = service
            .resolve(&SandboxPolicyRequest {
                session: Some(&invalid),
                mode: None,
            })
            .expect_err("rejected");
        assert_eq!(error.name(), "SandboxInvalidRootError");
        assert_eq!(error.code(), SANDBOX_INVALID_ROOT);
        assert_eq!(
            error.to_string(),
            "Invalid sandbox workspace root \"/invalid\\u0000session\": the Session working directory \
             must be an absolute execution-world path without NUL bytes"
        );
        let relative = session("sess-relative-cwd", Some("relative/dir"));
        assert!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&relative),
                    mode: None
                })
                .is_err()
        );
    }

    #[test]
    fn session_writable_root_registrations_are_isolated_and_disposed_individually() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            additional_writable_roots: vec![PathBuf::from("/shared")],
            ..SandboxPolicyConfig::default()
        });
        let first = session("first", Some("/workspace"));
        let second = session("second", Some("/workspace"));
        let resolve = |session: Option<&SessionPolicyContext>| {
            service
                .resolve(&SandboxPolicyRequest {
                    session,
                    mode: None,
                })
                .expect("policy")
                .additional_writable_roots
        };

        assert_eq!(resolve(Some(&first)), Some(vec![PathBuf::from("/shared")]));
        let remove = service
            .register_writable_root(&first, PathBuf::from("/memory"))
            .expect("grant");
        let granted = resolve(Some(&first));
        assert_eq!(
            granted,
            Some(vec![PathBuf::from("/shared"), PathBuf::from("/memory")])
        );
        // Other sessions and agentless calls are unaffected.
        assert_eq!(resolve(Some(&second)), Some(vec![PathBuf::from("/shared")]));
        assert_eq!(resolve(None), Some(vec![PathBuf::from("/shared")]));
        // A resumed session is a new live context: grants never leak into it.
        let resumed = session("first", Some("/workspace"));
        assert_eq!(
            resolve(Some(&resumed)),
            Some(vec![PathBuf::from("/shared")])
        );

        drop(remove);
        assert_eq!(resolve(Some(&first)), Some(vec![PathBuf::from("/shared")]));
        // The previously resolved policy is a detached snapshot.
        assert_eq!(
            granted,
            Some(vec![PathBuf::from("/shared"), PathBuf::from("/memory")])
        );
    }

    #[test]
    fn duplicate_grants_are_deduplicated_but_independently_owned() {
        let service = service(SandboxPolicyConfig {
            mode: Some(SandboxMode::WorkspaceWrite),
            additional_writable_roots: vec![PathBuf::from("/shared")],
            ..SandboxPolicyConfig::default()
        });
        let active = session("duplicates", None);
        let resolve = || {
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&active),
                    mode: None,
                })
                .expect("policy")
                .additional_writable_roots
        };

        let first_memory = service
            .register_writable_root(&active, PathBuf::from("/memory"))
            .expect("grant");
        let plugin_only = service
            .register_writable_root(&active, PathBuf::from("/plugin-only"))
            .expect("grant");
        let shared_again = service
            .register_writable_root(&active, PathBuf::from("/shared"))
            .expect("grant");
        let second_memory = service
            .register_writable_root(&active, PathBuf::from("/memory"))
            .expect("grant");
        assert_eq!(
            resolve(),
            Some(vec![
                PathBuf::from("/shared"),
                PathBuf::from("/memory"),
                PathBuf::from("/plugin-only")
            ])
        );
        drop(first_memory);
        assert_eq!(
            resolve(),
            Some(vec![
                PathBuf::from("/shared"),
                PathBuf::from("/plugin-only"),
                PathBuf::from("/memory")
            ])
        );
        drop(second_memory);
        assert_eq!(
            resolve(),
            Some(vec![
                PathBuf::from("/shared"),
                PathBuf::from("/plugin-only")
            ])
        );
        drop(shared_again);
        drop(plugin_only);
        assert_eq!(resolve(), Some(vec![PathBuf::from("/shared")]));
    }

    #[test]
    fn an_invalid_registration_directory_is_rejected_without_a_grant() {
        let service = service(SandboxPolicyConfig::default());
        let active = session("invalid", None);
        for directory in ["relative/memory", "/memory\0invalid"] {
            let error = service
                .register_writable_root(&active, PathBuf::from(directory))
                .expect_err("rejected");
            assert!(
                error
                    .to_string()
                    .contains("absolute execution-world paths without NUL bytes")
            );
        }
        assert_eq!(
            service
                .resolve(&SandboxPolicyRequest {
                    session: Some(&active),
                    mode: None
                })
                .expect("policy")
                .additional_writable_roots,
            None
        );
    }

    #[test]
    fn render_policy_context_matches_the_ts_texts() {
        let policy = |mode, root: &str, additional| SandboxExecutionPolicy {
            mode,
            workspace_root: PathBuf::from(root),
            additional_writable_roots: additional,
            session_id: None,
        };
        assert_eq!(
            render_policy_context(&policy(SandboxMode::ReadOnly, "/projects/current", None)),
            "Current DSH file policy: read-only. Any available operation enforced by the DSH file \
             sandbox cannot modify files in the standing mode. Do not refuse a required \
             modification from this policy alone: try an available tool normally and follow any \
             denial and escalation guidance it returns."
        );
        assert_eq!(
            render_policy_context(&policy(
                SandboxMode::WorkspaceWrite,
                "/projects/../projects/current",
                None
            )),
            "Current DSH file policy: workspace-write. Any available operation enforced by the \
             DSH file sandbox may modify files under the session workspace: \
             \"/projects/../projects/current\". Some platform temporary areas may also be writable."
        );
        assert_eq!(
            render_policy_context(&policy(
                SandboxMode::DangerFullAccess,
                "/projects/current",
                None
            )),
            "Current DSH file policy: danger-full-access. The DSH file sandbox does not restrict \
             file modifications by available operations."
        );
        assert_eq!(
            render_policy_context(&policy(
                SandboxMode::WorkspaceWrite,
                "/projects/current",
                Some(vec![
                    PathBuf::from("/projects/shared/.git"),
                    PathBuf::from("/projects/shared/worktrees")
                ])
            )),
            "Current DSH file policy: workspace-write. Any available operation enforced by the \
             DSH file sandbox may modify files under the session workspace: \"/projects/current\". \
             Additional writable directories: \
             [\"/projects/shared/.git\",\"/projects/shared/worktrees\"]. On Windows, these \
             additional grants apply to file tools only, not sandboxed processes. Some platform \
             temporary areas may also be writable."
        );
        // Extra directories grant nothing under read-only and are not advertised.
        assert_eq!(
            render_policy_context(&policy(
                SandboxMode::ReadOnly,
                "/projects/current",
                Some(vec![PathBuf::from("/projects/shared/.git")])
            )),
            render_policy_context(&policy(SandboxMode::ReadOnly, "/projects/current", None))
        );
    }
}
