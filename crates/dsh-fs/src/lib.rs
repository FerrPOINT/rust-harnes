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
//! the apply_patch tool, system-prompt guidance sections, and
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
mod read_image;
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
pub use read_image::{ReadImageSource, ReadImageTool, image_attachment_failure};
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
    attachment_reader: Option<Arc<dyn AttachmentReader>>,
}

/// Shared state of the five tools: the workspace boundary and the resolved
/// caps.
pub(crate) struct FsContext {
    pub policy: Arc<WorkspacePolicy>,
    pub config: FsToolsConfig,
}

/// Reads only file attachments admitted to the current session.
#[async_trait::async_trait]
pub trait AttachmentReader: Send + Sync {
    /// Return the admitted, verified file, or decline an unrelated path.
    async fn open(&self, path: &str) -> Result<Option<std::fs::File>, FsError>;
}

impl FsTools {
    /// The capability used for project-local filesystem access.
    pub fn workspace_directory(&self) -> &cap_std::fs::Dir {
        self.ctx.policy.directory()
    }

    /// Resolve and open files with the same capability as the model's file tools.
    pub fn workspace_policy(&self) -> &WorkspacePolicy {
        &self.ctx.policy
    }

    /// Share the verified policy with other workspace-backed services.
    pub fn shared_workspace_policy(&self) -> Arc<WorkspacePolicy> {
        Arc::clone(&self.ctx.policy)
    }

    /// Tools bound to the workspace root `root` (canonicalized at
    /// construction; must exist and be a directory) with default caps.
    pub fn new(root: &std::path::Path) -> Result<Self, FsError> {
        Self::with_config(root, FsToolsConfig::default())
    }

    /// Tools bound to `root` with explicit caps.
    pub fn with_config(root: &std::path::Path, config: FsToolsConfig) -> Result<Self, FsError> {
        Ok(Self::from_policy(WorkspacePolicy::new(root)?, config))
    }

    /// Adopt the directory inherited by a dedicated helper before serving requests.
    pub fn from_current_dir() -> Result<Self, FsError> {
        Ok(Self::from_policy(
            WorkspacePolicy::from_current_dir()?,
            FsToolsConfig::default(),
        ))
    }

    fn from_policy(policy: WorkspacePolicy, config: FsToolsConfig) -> Self {
        Self {
            ctx: Arc::new(FsContext {
                policy: Arc::new(policy),
                config,
            }),
            attachment_reader: None,
        }
    }

    /// Bind the five tools to a directory selected through the current scope.
    pub fn in_subdirectory(&self, path: &str) -> Result<Self, FsError> {
        let policy = self.ctx.policy.open_subdirectory(path)?;
        Ok(Self {
            ctx: Arc::new(FsContext {
                policy: Arc::new(policy),
                config: self.ctx.config.clone(),
            }),
            attachment_reader: self.attachment_reader.clone(),
        })
    }

    /// Permit `read` to open exact verified attachments for the bound session.
    /// Workspace capabilities used by other tools are unaffected.
    pub fn with_attachment_reader(mut self, reader: Arc<dyn AttachmentReader>) -> Self {
        self.attachment_reader = Some(reader);
        self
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
        self.register_with_access(registry, scope, true)
    }

    /// Register the declarations permitted by the effective file policy.
    pub fn register_with_access(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
        writable: bool,
    ) -> Result<Vec<Registration>, RegistryError> {
        let mut registrations = vec![registry.register(
            scope,
            Arc::new(ReadTool::new(&self.ctx, self.attachment_reader.clone())),
        )?];
        if writable {
            registrations.push(registry.register(scope, Arc::new(WriteTool::new(&self.ctx)))?);
            registrations.push(registry.register(scope, Arc::new(EditTool::new(&self.ctx)))?);
        }
        registrations.extend([
            registry.register(scope, Arc::new(GlobTool::new(&self.ctx)))?,
            registry.register(scope, Arc::new(GrepTool::new(&self.ctx)))?,
            registry.on_post_execute(scope, glob::glob_spill_hook(self.ctx.clone())),
            registry.on_post_execute(scope, grep::grep_spill_hook(self.ctx.clone())),
        ]);
        Ok(registrations)
    }

    /// Bind image reads to this workspace and the current model step.
    pub fn register_image_reader(
        &self,
        registry: &ToolRegistry,
        scope: ScopeId,
        store: dsh_attachment::AttachmentStore,
        model: &str,
        accepts_images: bool,
    ) -> Result<Registration, RegistryError> {
        registry.register(
            Some(scope),
            Arc::new(ReadImageTool::new(
                Arc::new(read_image::LocalImageSource {
                    ctx: self.ctx.clone(),
                    attachment_reader: self.attachment_reader.clone(),
                    store,
                }),
                model.to_owned(),
                accepts_images,
            )),
        )
    }
}

impl FsContext {
    async fn open_read(
        &self,
        path: &str,
        attachment_reader: Option<&dyn AttachmentReader>,
    ) -> Result<(std::fs::File, String), FsError> {
        let target = match self.policy.resolve(path) {
            Ok(target) => target,
            Err(error @ FsError::OutsideRoot { .. }) => {
                if let Some(reader) = attachment_reader
                    && let Some(file) = reader.open(path).await?
                {
                    return Ok((file, path.to_owned()));
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let file = self.policy.open_regular(&target)?;
        Ok((file, target.display))
    }
}
