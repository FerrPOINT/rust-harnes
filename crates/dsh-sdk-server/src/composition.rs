//! The SDK server composition: session store, provider routes, and the tool
//! registry the created agents share (`SdkComposition`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::working_directory::SshProfile;
use dsh_attachment::AttachmentStore;
use dsh_compaction::BasicCompactionConfig;
use dsh_llm::provider::LlmProvider;
use dsh_protocol::events::SandboxMode;
use dsh_remote::lsp::LspTools;
use dsh_session::JsonlStore;
use dsh_shell::persistent::PersistentShell;
use dsh_tools::ToolRegistry;

use crate::commands::SdkCommandScopes;

/// Everything the server needs to create and drive sessions.
///
/// The registry is shared by reference: `ToolRegistry` clones share the
/// contribution state, so server-level hooks (the approval bridge) apply to
/// every agent the loop factory creates.
pub struct SdkComposition {
    /// Session persistence root.
    pub store: JsonlStore,
    /// Durable images shared with the provider for this profile.
    pub attachments: AttachmentStore,
    /// Provider routes by id (`deepseek-official` for the default profile).
    pub providers: HashMap<String, Arc<dyn LlmProvider>>,
    /// The registry for shared contributions and session-scoped tools.
    pub registry: ToolRegistry,
    /// Canonical MCP profile path, protected from workspace access.
    mcp_profile: Option<PathBuf>,
    pub(crate) mcp: Option<Arc<dsh_mcp::McpManager>>,
    /// Trusted command descriptors, resolved against the receiving ordinary session.
    pub command_scopes: SdkCommandScopes,
    /// Initial sandbox mode for freshly created sessions.
    pub sandbox_mode: SandboxMode,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub ssh: Option<SshProfile>,
    /// TypeScript execution enabled for local Linux sessions.
    #[cfg(target_os = "linux")]
    pub local_ptc: Option<crate::ptc::PtcConfig>,
    /// Canonical profile path that must stay outside the workspace.
    #[cfg(target_os = "linux")]
    pub local_ptc_config_file: Option<std::path::PathBuf>,
    /// Context compaction policy shared by all sessions.
    pub compaction: BasicCompactionConfig,
    /// Language servers enabled by the trusted profile.
    pub lsp: Option<Arc<LspTools>>,
    /// Persistent Bash selected by this profile.
    pub persistent_shell: Option<Arc<PersistentShell>>,
}

impl SdkComposition {
    /// A composition over one JSONL store root with no tools and no
    /// providers; register routes with [`Self::with_provider`].
    pub fn new(store: JsonlStore) -> Self {
        let attachments = AttachmentStore::under_catalog(store.root());
        Self {
            store,
            attachments,
            providers: HashMap::new(),
            registry: ToolRegistry::new(),
            mcp_profile: None,
            mcp: None,
            command_scopes: SdkCommandScopes::default(),
            sandbox_mode: SandboxMode::WorkspaceWrite,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ssh: None,
            #[cfg(target_os = "linux")]
            local_ptc: None,
            #[cfg(target_os = "linux")]
            local_ptc_config_file: None,
            compaction: BasicCompactionConfig::default(),
            lsp: None,
            persistent_shell: None,
        }
    }

    /// Keep durable stores and operator profiles outside the file capability.
    pub fn check_workspace(&self, workspace: &Path) -> Result<(), crate::error::SdkError> {
        self.store.check_workspace(workspace)?;
        JsonlStore::for_workspace(self.attachments.root(), workspace)?;
        if let Some(profile) = self.command_scopes.profile() {
            let workspace = workspace
                .canonicalize()
                .map_err(dsh_session::SessionError::Io)?;
            if profile.starts_with(&workspace) {
                return Err(crate::error::SdkError::validation(
                    "SDK command scopes require an explicit configuration file outside the workspace",
                ));
            }
        }
        if let Some(profile) = &self.mcp_profile {
            let workspace = workspace
                .canonicalize()
                .map_err(dsh_session::SessionError::Io)?;
            if profile.starts_with(&workspace) {
                return Err(crate::error::SdkError::validation(
                    "MCP requires an explicit configuration file outside the workspace",
                ));
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(config) = &self.local_ptc_config_file {
            let workspace = workspace
                .canonicalize()
                .map_err(dsh_session::SessionError::Io)?;
            if config.starts_with(&workspace) {
                return Err(crate::error::SdkError::validation(
                    "local PTC requires an explicit configuration file outside the workspace",
                ));
            }
        }
        Ok(())
    }

    /// Use the profile's shared registry and keep its MCP configuration outside session workspaces.
    pub fn with_mcp_profile(
        mut self,
        registry: ToolRegistry,
        mcp: Option<Arc<dsh_mcp::McpManager>>,
        profile: Option<PathBuf>,
    ) -> Self {
        self.registry = registry;
        self.mcp = mcp;
        self.mcp_profile = profile;
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_ssh(mut self, ssh: Option<SshProfile>) -> Self {
        self.ssh = ssh;
        self
    }

    #[cfg(target_os = "linux")]
    pub fn with_local_ptc(
        mut self,
        ptc: Option<crate::ptc::PtcConfig>,
        config_file: Option<std::path::PathBuf>,
    ) -> Self {
        self.local_ptc = ptc;
        self.local_ptc_config_file = config_file;
        self
    }

    /// Select the initial sandbox mode applied to new sessions.
    pub fn with_sandbox_mode(mut self, mode: SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Apply trusted command bindings for explicitly configured sessions.
    pub fn with_command_scopes(mut self, scopes: SdkCommandScopes) -> Self {
        self.command_scopes = scopes;
        self
    }

    /// Configure automatic pressure and summary requests for this profile.
    pub fn with_compaction(mut self, config: BasicCompactionConfig) -> Self {
        self.compaction = config;
        self
    }

    pub fn with_lsp(mut self, lsp: Option<Arc<LspTools>>) -> Self {
        self.lsp = lsp;
        self
    }

    pub fn with_persistent_shell(mut self, bash: Option<Arc<PersistentShell>>) -> Self {
        self.persistent_shell = bash;
        self
    }

    /// Register one provider route, keyed by its `provider_info().id`.
    pub fn with_provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.providers
            .insert(provider.provider_info().id.clone(), provider);
        self
    }
}
