//! dsh-shell — the `bash` tool for the Rust harness core.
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
//! Deliberately not ported (see the crate README): the Cordis plugin
//! mechanics, sandbox modes and escalation (`sandbox_permissions` /
//! `justification` are rejected as unadvertised — track T3.8), background
//! jobs and timeout promotion (the `dsh-jobs` registry is not ported), remote
//! execution environments, the managed `DSH_*` environment snapshot and the
//! credential scrub, and the SIGTERM→SIGKILL kill escalation (this port
//! SIGKILLs the shell on timeout).

mod config;
mod error;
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
pub use shell::{PersistentShell, ShellRunResult};
pub use spill::{RETRIEVAL_HINT, SpillRef, save_text};

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use dsh_tools::{Registration, RegistryError, ScopeId, ToolRegistry};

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
    /// The `bash` tool bound to the workspace root `root` (canonicalized at
    /// construction; must exist and be a directory) with default caps.
    pub fn new(root: &Path) -> Result<Self, ShellError> {
        Self::with_config(root, ShellToolsConfig::default())
    }

    /// The `bash` tool bound to `root` with explicit caps.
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
                default_spill_dir: OnceLock::new(),
            }),
        })
    }

    /// Register `bash` in `scope` (`None` = the global layer), plus its
    /// `tools/post-execute` retention hook (the TS spill-policy recovery for
    /// over-budget results).
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        Ok(vec![
            registry.register(scope, Arc::new(tool::BashTool::new(&self.ctx)))?,
            registry.on_post_execute(scope, tool::bash_retention_hook(self.ctx.clone())),
        ])
    }
}
