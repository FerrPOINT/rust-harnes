//! Typed failures of the shell tool and executor.
//!
//! [`ShellError`] carries the executor's own codes; spawn failures carry the
//! `SUBPROCESS_*` vocabulary of `@deepseek-ai/dsh-subprocess`
//! (`subprocessSpawnFailure`). Invalid model arguments become the
//! `ToolArgsError`/`INVALID_ARGS` identity of `packages/core/tools`.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_sandbox::{SandboxConfigError, SandboxError};
use dsh_tools::ToolFailure;

/// Error name recorded for executor failures (`ShellError`).
pub const SHELL_ERROR_NAME: &str = "ShellError";
/// Error name recorded for spawn failures (the TS `SubprocessError`).
pub const SUBPROCESS_ERROR_NAME: &str = "SubprocessError";
/// Error name recorded for invalid model arguments (`ToolArgsError`).
pub const ARGS_ERROR_NAME: &str = "ToolArgsError";
/// Code of `ToolArgsError` (`INVALID_ARGS`).
pub const INVALID_ARGS: &str = "INVALID_ARGS";
/// Code of a spawn that failed with ENOENT (`SUBPROCESS_SPAWN_NOT_FOUND`).
pub const SUBPROCESS_SPAWN_NOT_FOUND: &str = "SUBPROCESS_SPAWN_NOT_FOUND";
/// Code of a spawn refused for another reason (`SUBPROCESS_SPAWN_FAILED`).
pub const SUBPROCESS_SPAWN_FAILED: &str = "SUBPROCESS_SPAWN_FAILED";
/// Code of a persistent shell that exited before the command completed.
pub const SHELL_DIED: &str = "SHELL_DIED";
/// Code of a lost marker protocol (`SHELL_DESYNC`).
pub const SHELL_DESYNC: &str = "SHELL_DESYNC";
/// Code of a shell-pipe I/O failure (`SHELL_IO`).
pub const SHELL_IO: &str = "SHELL_IO";
/// Code of an unusable resolved configuration (`SHELL_CONFIG`).
pub const SHELL_CONFIG: &str = "SHELL_CONFIG";

/// A shell executor or configuration failure with its stable code.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// The process sandbox rejected the launch.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    /// The configured process sandbox could not be initialized.
    #[error(transparent)]
    SandboxConfig(#[from] SandboxConfigError),
    /// The workspace root could not be canonicalized or is not a directory.
    #[error("invalid workspace root \"{path}\": {detail}")]
    Root {
        /// The offending path.
        path: String,
        /// The host error text.
        detail: String,
    },
    /// A resolved configuration field is not usable (the TS
    /// `assertServiceableBashConfig` failure).
    #[error("dsh-shell: {field} must be a positive finite number")]
    Config {
        /// The configuration field that cannot be used.
        field: &'static str,
    },
    /// The platform reported ENOENT for the program or the working
    /// directory (`SUBPROCESS_SPAWN_NOT_FOUND`).
    #[error("cannot start shell: the program or the working directory does not exist ({detail})")]
    SpawnNotFound {
        /// The platform error text.
        detail: String,
    },
    /// The platform refused the spawn for another reason
    /// (`SUBPROCESS_SPAWN_FAILED`).
    #[error("cannot start shell: {detail}")]
    SpawnFailed {
        /// The platform error text.
        detail: String,
    },
    /// The persistent shell exited (or its pipe closed) before the command
    /// reported its completion marker. The next call starts a fresh shell
    /// from the workspace root.
    #[error("the persistent bash shell exited before the command completed")]
    ShellDied,
    /// The completion marker could not be parsed; the shell is discarded.
    #[error("the persistent bash shell lost its completion marker: {detail}")]
    Desync {
        /// What the marker line carried instead.
        detail: String,
    },
    /// Writing to the shell's stdin failed.
    #[error("shell I/O failed: {detail}")]
    Io {
        /// The host error text.
        detail: String,
    },
}

impl ShellError {
    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Root { .. } | Self::Config { .. } | Self::SandboxConfig(_) => SHELL_CONFIG,
            Self::Sandbox(error) => error.code(),
            Self::SpawnNotFound { .. } => SUBPROCESS_SPAWN_NOT_FOUND,
            Self::SpawnFailed { .. } => SUBPROCESS_SPAWN_FAILED,
            Self::ShellDied => SHELL_DIED,
            Self::Desync { .. } => SHELL_DESYNC,
            Self::Io { .. } => SHELL_IO,
        }
    }

    fn error_name(&self) -> &'static str {
        match self {
            Self::SpawnNotFound { .. } | Self::SpawnFailed { .. } => SUBPROCESS_ERROR_NAME,
            Self::Sandbox(error) => error.name(),
            _ => SHELL_ERROR_NAME,
        }
    }
}

/// Classified failure identity of one shell error.
fn info(name: &str, code: &str) -> ToolErrorInfo {
    ToolErrorInfo {
        name: name.to_string(),
        code: code.to_string(),
        reason: None,
    }
}

impl From<ShellError> for ToolFailure {
    fn from(error: ShellError) -> Self {
        match error {
            ShellError::Sandbox(error) => error.into(),
            error => {
                ToolFailure::with_info(error.to_string(), info(error.error_name(), error.code()))
            }
        }
    }
}

/// `ToolArgsError`: violations of the parameter schema and of the value
/// constraints the schema cannot express, as one `invalid arguments: ...`
/// failure (TS `packages/core/tools/src/schema.ts`).
pub fn args_error(violations: Vec<String>) -> ToolFailure {
    ToolFailure::with_info(
        format!("invalid arguments: {}", violations.join("; ")),
        ToolErrorInfo {
            name: ARGS_ERROR_NAME.to_string(),
            code: INVALID_ARGS.to_string(),
            reason: None,
        },
    )
}
