//! The persistent Bash profile uses the owner-scoped terminal service.

use std::path::Path;
use std::sync::Arc;

use dsh_protocol::events::SandboxMode;
use dsh_remote::terminal::TerminalError;
use dsh_tools::{Registration, RegistryError, ScopeId, ToolRegistry};
use serde::Deserialize;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use dsh_remote::ssh::{HelperConnection, SshError};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tool;

/// Persistent Bash settings from the launch profile.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PersistentBashConfig {
    pub backend_type: String,
    pub timeout_ms: u32,
    pub max_output_chars: usize,
    pub description: String,
}

impl Default for PersistentBashConfig {
    fn default() -> Self {
        Self {
            backend_type: "shell".into(),
            timeout_ms: 300_000,
            max_output_chars: 16_000,
            description: "Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.".into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PersistentBashError {
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error(transparent)]
    Ssh(#[from] SshError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// The Bash tool mounted by a profile that selects an interactive PTY.
pub struct PersistentBash {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inner: tool::Backend,
}

impl std::fmt::Debug for PersistentBash {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("PersistentBash").finish_non_exhaustive()
    }
}

impl PersistentBash {
    pub fn new(config: PersistentBashConfig) -> Result<Self, PersistentBashError> {
        Self::validate(&config)?;
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: tool::Backend::local(config)?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(TerminalError::NoBackend(config.backend_type).into())
        }
    }

    /// Validate settings shared by the local and SSH PTY backends.
    pub fn validate(config: &PersistentBashConfig) -> Result<(), PersistentBashError> {
        if config.timeout_ms == 0
            || config.max_output_chars == 0
            || config.description.trim().is_empty()
        {
            return Err(TerminalError::Invalid(
                "persistent Bash requires positive bounds and a description",
            )
            .into());
        }
        if config.backend_type != "shell" {
            return Err(TerminalError::NoBackend(config.backend_type.clone()).into());
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn over_ssh(
        config: PersistentBashConfig,
        connection: Arc<HelperConnection>,
    ) -> Result<Self, PersistentBashError> {
        Self::validate_ssh(&config)?;
        if connection.terminal_mode().is_none() {
            return Err(TerminalError::NoBackend("SSH Bash".into()).into());
        }
        Ok(Self {
            inner: tool::Backend::ssh(config, connection),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn validate_ssh(config: &PersistentBashConfig) -> Result<(), PersistentBashError> {
        Self::validate(config)?;
        if config.timeout_ms > dsh_protocol::ssh::MAX_TERMINAL_TIMEOUT_MS {
            return Err(
                TerminalError::Invalid("SSH persistent Bash timeout exceeds 600000 ms").into(),
            );
        }
        Ok(())
    }

    pub fn attach(&self, scope: ScopeId) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.inner.attach(scope);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = scope;
    }

    pub async fn close(&self, scope: ScopeId) -> Result<(), PersistentBashError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.close(scope).await
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = scope;
            Ok(())
        }
    }

    pub fn register(
        self: &Arc<Self>,
        registry: &ToolRegistry,
        scope: ScopeId,
        workspace: &Path,
        mode: SandboxMode,
    ) -> Result<Registration, PersistentBashError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            tool::register(self.clone(), registry, scope, workspace, mode)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (registry, scope, workspace, mode);
            Err(TerminalError::NoBackend("shell".into()).into())
        }
    }
}
