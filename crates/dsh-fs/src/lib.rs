//! dsh-fs — workspace-scoped filesystem tools for the Rust harness core.
//!
//! Rust port of the model-facing file tools of the TypeScript harness:
//! `read`/`write`/`edit` from `@deepseek-ai/dsh-tool-fs`
//! (`packages/fs/tool-fs`) and `glob`/`grep` from
//! `@deepseek-ai/dsh-tool-fs-search` (`packages/fs/tool-fs-search`). The
//! tools register directly in the [`dsh_tools::ToolRegistry`] through
//! [`FsTools::register`] and run through the guarded `ToolPipeline`; the
//! approval seam belongs to the pipeline and needs nothing from this crate.
//!
//! Every tool resolves model-supplied paths against one workspace root owned
//! by [`WorkspacePolicy`]; a path that escapes the root fails loudly with
//! `FS_OUTSIDE_ROOT` instead of falling back to another base.
//!
//! Deliberately not ported (see the crate README): the Cordis plugin
//! mechanics, sandbox escalation (`sandbox_permissions`/`justification`),
//! remote execution environments, the read-before-write observation policy,
//! the apply_patch tool, image reading, system-prompt guidance sections, and
//! UI presentation projections beyond the replayable `meta` payloads.

mod args;
mod config;
mod diff;
mod edit;
mod error;
mod glob;
mod grep;
mod language;
mod policy;
mod read;
mod spill;
mod window;
mod write;

pub use config::FsToolsConfig;
pub use edit::EditTool;
pub use error::{FsError, SearchError, args_error};
pub use glob::GlobTool;
pub use grep::GrepTool;
pub use language::lang_hint_for_path;
pub use policy::{ResolvedTarget, WorkspacePolicy};
pub use read::ReadTool;
pub use write::WriteTool;

use std::sync::Arc;

use dsh_tools::{Registration, RegistryError, ScopeId, ToolRegistry};

/// Box an async block as a hook future, tying its lifetime to the captures
/// (the explicit coercion point `Box::pin` alone cannot express inside a
/// higher-ranked closure).
pub(crate) fn boxed<'a, T, F>(future: F) -> dsh_tools::BoxFuture<'a, T>
where
    F: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(future)
}

/// The five filesystem tools sharing one workspace policy and configuration.
///
/// Build once per workspace and register into a [`ToolRegistry`]; the
/// returned [`Registration`] handles remove exactly these registrations when
/// dropped.
pub struct FsTools {
    ctx: Arc<FsContext>,
}

/// Shared state of the five tools: the workspace boundary and the resolved
/// caps.
pub(crate) struct FsContext {
    pub policy: WorkspacePolicy,
    pub config: FsToolsConfig,
}

impl FsTools {
    /// Tools bound to the workspace root `root` (canonicalized at
    /// construction; must exist and be a directory) with default caps.
    pub fn new(root: &std::path::Path) -> Result<Self, FsError> {
        Self::with_config(root, FsToolsConfig::default())
    }

    /// Tools bound to `root` with explicit caps.
    pub fn with_config(root: &std::path::Path, config: FsToolsConfig) -> Result<Self, FsError> {
        let policy = WorkspacePolicy::new(root)?;
        Ok(Self {
            ctx: Arc::new(FsContext { policy, config }),
        })
    }

    /// Register `read`, `write`, `edit`, `glob`, and `grep` in `scope`
    /// (`None` = the global layer), in this order, plus the two search
    /// `tools/post-execute` spill hooks of `glob` and `grep` (the TS
    /// over-cap complete-result recovery).
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        let registrations = vec![
            registry.register(scope, Arc::new(ReadTool::new(&self.ctx)))?,
            registry.register(scope, Arc::new(WriteTool::new(&self.ctx)))?,
            registry.register(scope, Arc::new(EditTool::new(&self.ctx)))?,
            registry.register(scope, Arc::new(GlobTool::new(&self.ctx)))?,
            registry.register(scope, Arc::new(GrepTool::new(&self.ctx)))?,
            registry.on_post_execute(scope, glob::glob_spill_hook(self.ctx.clone())),
            registry.on_post_execute(scope, grep::grep_spill_hook(self.ctx.clone())),
        ];
        Ok(registrations)
    }
}
