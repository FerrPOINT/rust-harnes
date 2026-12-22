//! Persistent shell profiles use one shell per owning agent.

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
#[cfg(windows)]
mod windows;

const LOST_PREFIX: &str = "<response clipped><NOTE>The beginning of this command output was dropped by the terminal scrollback limit. The following text is the earliest retained output.</NOTE>\n";
const CLIPPED: &str = "<response clipped><NOTE>To save on context only part of this file has been shown to you. You should retry this tool after you have searched inside the file with `grep -n` to find the line numbers of what you are looking for.</NOTE>";

fn clip(text: &str, cap: usize, incomplete: bool) -> String {
    let mut remaining = cap;
    let clipped =
        text.char_indices()
            .find_map(|(offset, ch)| match remaining.checked_sub(ch.len_utf16()) {
                Some(next) => {
                    remaining = next;
                    None
                }
                None => Some(offset),
            });
    let prefix = if incomplete && !text.is_empty() {
        LOST_PREFIX
    } else {
        ""
    };
    let suffix = if clipped.is_some() || incomplete {
        CLIPPED
    } else {
        ""
    };
    format!("{prefix}{}{suffix}", &text[..clipped.unwrap_or(text.len())])
}

/// Persistent shell settings from the launch profile.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PersistentShellConfig {
    pub backend_type: String,
    pub timeout_ms: u32,
    pub max_output_chars: usize,
    pub description: String,
}

impl Default for PersistentShellConfig {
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
pub enum PersistentShellError {
    #[error("invalid persistent shell workspace {path}: {detail}")]
    Workspace { path: String, detail: String },
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error(transparent)]
    Ssh(#[from] SshError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// The shell tool mounted by a profile that selects a persistent backend.
pub struct PersistentShell {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inner: tool::Backend,
    #[cfg(windows)]
    inner: windows::Backend,
}

impl std::fmt::Debug for PersistentShell {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("PersistentShell").finish_non_exhaustive()
    }
}

impl PersistentShell {
    pub fn new(config: PersistentShellConfig) -> Result<Self, PersistentShellError> {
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

    /// Select the native persistent PowerShell backend.
    pub fn new_pwsh(config: PersistentShellConfig) -> Result<Self, PersistentShellError> {
        Self::validate(&config)?;
        #[cfg(windows)]
        {
            let mut config = config;
            if config.description == PersistentShellConfig::default().description {
                config.description = "Run commands in a persistent PowerShell shell. State, including the current directory and exported environment variables, persists across calls for this agent.".into();
            }
            Ok(Self {
                inner: windows::Backend::new(config),
            })
        }
        #[cfg(not(windows))]
        {
            Err(TerminalError::NoBackend("pwsh".into()).into())
        }
    }

    /// Validate settings shared by the local and SSH PTY backends.
    pub fn validate(config: &PersistentShellConfig) -> Result<(), PersistentShellError> {
        if config.timeout_ms == 0
            || config.max_output_chars == 0
            || config.description.trim().is_empty()
        {
            return Err(TerminalError::Invalid(
                "persistent shell requires positive bounds and a description",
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
        config: PersistentShellConfig,
        connection: Arc<HelperConnection>,
    ) -> Result<Self, PersistentShellError> {
        Self::validate_ssh(&config)?;
        if connection.terminal_mode().is_none() {
            return Err(TerminalError::NoBackend("SSH Bash".into()).into());
        }
        Ok(Self {
            inner: tool::Backend::ssh(config, connection),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn validate_ssh(config: &PersistentShellConfig) -> Result<(), PersistentShellError> {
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
        #[cfg(windows)]
        self.inner.attach(scope);
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = scope;
    }

    pub async fn close(&self, scope: ScopeId) -> Result<(), PersistentShellError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.close(scope).await
        }
        #[cfg(windows)]
        {
            self.inner.close(scope).await;
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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
    ) -> Result<Registration, PersistentShellError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            tool::register(self.clone(), registry, scope, workspace, mode)
        }
        #[cfg(windows)]
        {
            windows::register(self.clone(), registry, scope, workspace, mode)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (registry, scope, workspace, mode);
            Err(TerminalError::NoBackend("shell".into()).into())
        }
    }
}
