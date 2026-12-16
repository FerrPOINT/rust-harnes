//! Native Bash and PowerShell tools for the Rust harness core.
//!
//! Rust port of the model-facing bash tool and its local executor:
//! `@deepseek-ai/dsh-tool-bash` (`packages/shell/tool-bash`) for the tool
//! contract and rendering, `@deepseek-ai/dsh-bash-local`
//! (`packages/shell/bash-local`) for the executor budgets and the
//! request/spec split, `@deepseek-ai/dsh-tool-bash-persistent`
//! (`packages/shell/tool-bash-persistent`) for the persistent shell process
//! (one bash per calling agent; the current directory and exported variables
//! survive across calls), and the text arm of
//! `@deepseek-ai/dsh-spill-policy` (`packages/spill/spill-policy`) for the
//! token-budgeted retention hook with the spill locator.
//!
//! The canonical split is explicit: model arguments become a
//! [`ShellExecRequest`], [`ShellContext::resolve`] owns every default and cap
//! and returns a fully-specified [`ShellExecSpec`], and only the spec reaches
//! execution — no hidden defaults inside the run path.
//!
//! The tool registers directly in the [`dsh_tools::ToolRegistry`] through
//! [`ShellTools::register`] (plus one `tools/post-execute` retention hook) and
//! runs through the guarded `ToolPipeline`, so durable `tool/call` →
//! `tool/result` events stay pipeline-owned (model-visible ⟺ logged).
//!
//! CLI and SDK bind the shell to the committed working directory and sandbox
//! mode for each step. Confined Linux commands use the workspace Bubblewrap policy.
//! The SDK can authorize one widened command through
//! `sandbox_permissions` / `justification`. That command runs in a separate
//! shell. Explicit background commands use the same sandbox binding with a
//! separate shell and record their lifecycle in the owning agent's session.

mod config;
mod error;
mod jobs;
pub mod persistent;
mod render;
mod request;
mod retention;
mod shell;
mod spill;
mod tool;

pub use config::{
    DEFAULT_TIMEOUT_MS, MAX_OUTPUT_BYTES, MAX_SPILL_BYTES, MAX_TIMEOUT_MS, ShellToolsConfig,
};
pub use error::{ShellError, args_error};
pub use render::{CollectedOutput, render_result};
pub use request::{ShellExecRequest, ShellExecSpec};
pub use shell::ShellRunResult;
pub use spill::{RETRIEVAL_HINT, SpillRef, save_text};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ids::ToolCallId;
use dsh_sandbox::escalation::EscalationApprover;
use dsh_sandbox::local::{LocalSandboxConfig, LocalSandboxProvider};
use dsh_tools::{Registration, RegistryError, ScopeId, ToolExecution, ToolRegistry};

/// Approval channel for one shell call, scoped by its executor identity.
pub type ShellApprover = dyn EscalationApprover<ToolExecution, ToolCallId>;

/// Box an async block as a hook future (the explicit coercion point
/// `Box::pin` alone cannot express inside a higher-ranked closure).
pub(crate) fn boxed<'a, T, F>(future: F) -> dsh_tools::BoxFuture<'a, T>
where
    F: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(future)
}

/// The `bash` tool set: one tool registration plus the retention hook,
/// sharing one configuration and the per-agent persistent shells.
///
/// Build once per workspace and register into a [`ToolRegistry`]; the
/// returned [`Registration`] handles remove exactly these registrations when
/// dropped.
pub struct ShellTools {
    ctx: Arc<ShellContext>,
}

/// Shared state: the workspace default working directory, the resolved caps,
/// the per-agent persistent shell processes, and the lazy default spill
/// directory.
pub(crate) struct ShellContext {
    /// Canonical default working directory (the session workspace root).
    pub root: PathBuf,
    /// Deployment-resolved caps.
    pub config: ShellToolsConfig,
    /// Per-agent persistent shells, keyed by the calling scope (`None` for
    /// standalone calls). Shells spawn lazily on the first call.
    pub shells: shell::ShellRegistry,
    /// Background work attached to each exact driving agent.
    jobs: Mutex<HashMap<ScopeId, Arc<jobs::Jobs>>>,
    /// Runner configuration shared by the shell processes in this session.
    pub runner: LocalSandboxProvider,
    /// Lazily created private per-process spill directory, used when the
    /// config names no explicit spill root (the TS private tmpdir spill).
    default_spill_dir: OnceLock<PathBuf>,
}

impl ShellContext {
    /// The directory receiving spill files: the configured root, or a
    /// lazily created private per-process directory under the OS temp dir.
    pub fn spill_dir(&self) -> PathBuf {
        if let Some(root) = &self.config.spill_root {
            return root.clone();
        }
        self.default_spill_dir
            .get_or_init(|| std::env::temp_dir().join(format!("dsh-shell-{}", std::process::id())))
            .clone()
    }
}

impl ShellTools {
    /// The native shell tool bound to the workspace root `root` (canonicalized at
    /// construction; must exist and be a directory) with default caps.
    pub fn new(root: &Path) -> Result<Self, ShellError> {
        Self::with_config(root, ShellToolsConfig::default())
    }

    /// The native shell tool bound to `root` with explicit caps.
    pub fn with_config(root: &Path, config: ShellToolsConfig) -> Result<Self, ShellError> {
        let root = root.canonicalize().map_err(|error| ShellError::Root {
            path: root.display().to_string(),
            detail: error.to_string(),
        })?;
        if !root.is_dir() {
            return Err(ShellError::Root {
                path: root.display().to_string(),
                detail: "not a directory".to_string(),
            });
        }
        config.assert_serviceable()?;
        Ok(Self {
            ctx: Arc::new(ShellContext {
                root,
                config,
                shells: shell::ShellRegistry::new(),
                jobs: Mutex::new(HashMap::new()),
                runner: LocalSandboxProvider::new(LocalSandboxConfig::default())?,
                default_spill_dir: OnceLock::new(),
            }),
        })
    }

    /// Give an agent a job owner with its actual session journal.
    pub async fn attach_agent(&self, agent: &dsh_loop::Agent) {
        let jobs = jobs::Jobs::attach(agent).await;
        self.ctx
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(agent.scope(), jobs);
    }

    /// Reap jobs and persistent shells before the owner closes its journal.
    pub async fn close_agent(&self, scope: ScopeId) {
        let jobs = self
            .ctx
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope);
        if let Some(jobs) = jobs {
            jobs.shutdown().await;
        }
        self.ctx.shells.close(scope).await;
    }

    /// Retire the idle shell before applying a different file policy. Active
    /// background commands keep their owner and block the policy change.
    pub async fn retire_shell_for_policy_change(&self, scope: ScopeId) -> bool {
        let has_running_jobs = self
            .ctx
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&scope)
            .is_some_and(|jobs| jobs.has_running());
        if has_running_jobs {
            return false;
        }
        self.ctx.shells.close(scope).await;
        true
    }

    /// Register the native shell with the current step's directory and sandbox mode,
    /// plus its `tools/post-execute` retention hook.
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
        cwd: &Path,
        mode: SandboxMode,
        approver: Option<Arc<ShellApprover>>,
    ) -> Result<Vec<Registration>, RegistryError> {
        let jobs = scope.and_then(|scope| {
            self.ctx
                .jobs
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&scope)
                .cloned()
        });
        let mut registrations = vec![
            registry.register(
                scope,
                Arc::new(tool::ShellTool::new(
                    &self.ctx,
                    cwd,
                    mode,
                    approver,
                    jobs.clone(),
                )),
            )?,
            registry.on_post_execute(scope, tool::shell_retention_hook(self.ctx.clone())),
        ];
        if let Some(jobs) = jobs {
            for tool in jobs::definitions(jobs) {
                registrations.push(registry.register(scope, tool)?);
            }
        }
        Ok(registrations)
    }
}
