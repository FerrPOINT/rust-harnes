//! The dsh-cli error type: configuration failures, usage violations, and
//! runtime failures of the profile runs. Typed per the workspace convention;
//! the process layer maps `Usage` to exit code 2 and everything else to 1.

use std::path::PathBuf;

use dsh_llm::error::LlmError;
use dsh_loop::LoopError;
use dsh_session::SessionError;
use thiserror::Error;

/// One CLI failure.
#[derive(Debug, Error)]
pub enum CliError {
    /// The explicitly named config file could not be read.
    #[error("dsh-rs: cannot read config {path}: {source}")]
    ConfigIo {
        /// The config path.
        path: PathBuf,
        /// The I/O failure.
        source: std::io::Error,
    },
    /// The config file is not valid TOML or violates the schema.
    #[error("dsh-rs: cannot parse config {path}: {source}")]
    ConfigParse {
        /// The config path.
        path: PathBuf,
        /// The TOML failure.
        source: toml::de::Error,
    },
    /// The parsed config failed validation.
    #[error("dsh-rs: config {path}: {message}")]
    ConfigInvalid {
        /// The config path (`<defaults>` when no file was loaded).
        path: String,
        /// What is invalid.
        message: String,
    },
    /// No provider credential is available.
    #[error(
        "dsh-rs: no DeepSeek API key: set {API_KEY_ENV} in the credential store or launch environment"
    )]
    MissingCredential,
    /// The harness could not load its credential sources.
    #[error("dsh-rs: {0}")]
    Credentials(#[from] dsh_config::CredentialError),
    /// An invocation combination the selected profile does not accept.
    #[error("{0}")]
    Usage(String),
    /// A runtime failure of the profile run.
    #[error("dsh-rs: {0}")]
    Runtime(String),
    /// Provider configuration or streaming failure.
    #[error("dsh-rs: llm: {0}")]
    Llm(#[from] LlmError),
    /// An operator-configured MCP server could not start.
    #[error("dsh-rs: {0}")]
    Mcp(#[from] dsh_mcp::McpError),
    /// Agent loop failure.
    #[error("dsh-rs: {0}")]
    Loop(#[from] LoopError),
    /// Session persistence failure.
    #[error("dsh-rs: {0}")]
    Session(#[from] SessionError),
}

/// The environment variable naming the DeepSeek credential.
pub const API_KEY_ENV: &str = dsh_llm::deepseek::API_KEY_ENV;

impl CliError {
    /// A validation failure tied to a config source.
    pub fn config_invalid(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self::ConfigInvalid {
            path: path.into(),
            message: message.into(),
        }
    }

    /// A usage violation (exit code 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// The process exit code of this failure: 2 for usage, 1 otherwise.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => 2,
            _ => 1,
        }
    }
}
