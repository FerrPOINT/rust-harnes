//! Validated configuration of the MCP server list.
//!
//! Port of `packages/mcp/mcp-client/src/config.ts`: one entry per server,
//! discriminated on `transport` (`stdio` / `streamable-http`). Field names
//! follow the TS camelCase wire shape so a configuration can be authored as
//! JSON/TOML and deserialized directly. [`ServerConfig::validate`] is the one
//! explicit resolve step — misconfiguration fails loud before any connection
//! is attempted. OAuth, credential templates, and the reconnect policy of the
//! TS schema are not ported (see the crate README).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::McpError;

/// Valid `serverName`, kept below the public tool-name budget (TS
/// `SERVER_NAME_PATTERN`).
pub const SERVER_NAME_PATTERN: &str = "^[A-Za-z0-9_-]{1,32}$";

/// Default timeout of one MCP tool call (`DEFAULT_TOOL_CALL_TIMEOUT_MS`).
pub const DEFAULT_TOOL_CALL_TIMEOUT_MS: u64 = 60_000;

/// Default budget for transport closure and local cleanup
/// (`DEFAULT_CLOSE_TIMEOUT_MS`).
pub const DEFAULT_CLOSE_TIMEOUT_MS: u64 = 5_000;

/// Default UTF-8 byte limit for attributed server instructions
/// (`DEFAULT_MAX_INSTRUCTION_BYTES`).
pub const DEFAULT_MAX_INSTRUCTION_BYTES: usize = 32_768;

fn default_tool_call_timeout_ms() -> u64 {
    DEFAULT_TOOL_CALL_TIMEOUT_MS
}

fn default_close_timeout_ms() -> u64 {
    DEFAULT_CLOSE_TIMEOUT_MS
}

fn default_max_instruction_bytes() -> usize {
    DEFAULT_MAX_INSTRUCTION_BYTES
}

/// Configuration of one stdio MCP server (`StdioConfig`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StdioConfig {
    /// Stable local namespace of this server's public tool names
    /// (`mcp__<serverName>__<rawName>`); must match [`SERVER_NAME_PATTERN`].
    pub server_name: String,
    /// Executable used to start the server.
    pub command: String,
    /// Arguments passed directly, without shell interpolation.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment of the child process. The port spawns with a cleared
    /// environment plus exactly these variables (TS merges them onto the
    /// scrubbed parent env instead).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory of the child process.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Timeout of one tool call, in milliseconds.
    #[serde(default = "default_tool_call_timeout_ms")]
    pub tool_call_timeout_ms: u64,
    /// Budget of one connection attempt plus its initial tool sync, in
    /// milliseconds.
    #[serde(default)]
    pub startup_timeout_ms: Option<u64>,
    /// Budget for transport closure and local cleanup, in milliseconds.
    #[serde(default = "default_close_timeout_ms")]
    pub close_timeout_ms: u64,
    /// UTF-8 byte limit for attributed server instructions.
    #[serde(default = "default_max_instruction_bytes")]
    pub max_instruction_bytes: usize,
}

/// Configuration of one Streamable HTTP MCP server (`StreamableHttpConfig`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamableHttpConfig {
    /// Stable local namespace of this server's public tool names.
    pub server_name: String,
    /// MCP endpoint URL (`http`/`https`).
    pub url: String,
    /// Additional headers attached to MCP requests.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Timeout of one tool call, in milliseconds.
    #[serde(default = "default_tool_call_timeout_ms")]
    pub tool_call_timeout_ms: u64,
    /// Budget of one connection attempt plus its initial tool sync, in
    /// milliseconds.
    #[serde(default)]
    pub startup_timeout_ms: Option<u64>,
    /// Budget for transport closure and local cleanup, in milliseconds.
    #[serde(default = "default_close_timeout_ms")]
    pub close_timeout_ms: u64,
    /// UTF-8 byte limit for attributed server instructions.
    #[serde(default = "default_max_instruction_bytes")]
    pub max_instruction_bytes: usize,
}

/// Configuration of one MCP server, discriminated on `transport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "kebab-case")]
pub enum ServerConfig {
    /// Child-process stdio transport (`"stdio"`).
    Stdio(StdioConfig),
    /// Streamable HTTP transport (`"streamable-http"`).
    StreamableHttp(StreamableHttpConfig),
}

impl ServerConfig {
    /// The server's stable local namespace.
    pub fn server_name(&self) -> &str {
        match self {
            Self::Stdio(config) => &config.server_name,
            Self::StreamableHttp(config) => &config.server_name,
        }
    }

    /// Timeout of one tool call.
    pub fn tool_call_timeout(&self) -> Duration {
        let ms = match self {
            Self::Stdio(config) => config.tool_call_timeout_ms,
            Self::StreamableHttp(config) => config.tool_call_timeout_ms,
        };
        Duration::from_millis(ms)
    }

    /// Budget of one connection attempt plus its initial tool sync.
    pub fn startup_timeout(&self) -> Option<Duration> {
        match self {
            Self::Stdio(config) => config.startup_timeout_ms,
            Self::StreamableHttp(config) => config.startup_timeout_ms,
        }
        .map(Duration::from_millis)
    }

    /// Budget for transport closure and local cleanup.
    pub fn close_timeout(&self) -> Duration {
        let ms = match self {
            Self::Stdio(config) => config.close_timeout_ms,
            Self::StreamableHttp(config) => config.close_timeout_ms,
        };
        Duration::from_millis(ms)
    }

    /// UTF-8 byte limit for attributed server instructions.
    pub fn max_instruction_bytes(&self) -> usize {
        match self {
            Self::Stdio(config) => config.max_instruction_bytes,
            Self::StreamableHttp(config) => config.max_instruction_bytes,
        }
    }

    /// Validate the entry and resolve it for connection
    /// (`McpClientHost.validate`): every failure names the server and the
    /// offending field.
    pub fn validate(&self) -> Result<(), McpError> {
        let server = self.server_name().to_string();
        if !valid_server_name(&server) {
            return Err(McpError::InvalidServerName { name: server });
        }
        let invalid = |field: &str, reason: &str| McpError::InvalidConfig {
            server: server.clone(),
            field: field.to_string(),
            reason: reason.to_string(),
        };
        if self.tool_call_timeout().is_zero() {
            return Err(invalid("toolCallTimeoutMs", "must be positive"));
        }
        if self.close_timeout().is_zero() {
            return Err(invalid("closeTimeoutMs", "must be positive"));
        }
        if let Some(startup) = self.startup_timeout()
            && startup.is_zero()
        {
            return Err(invalid("startupTimeoutMs", "must be positive"));
        }
        if self.max_instruction_bytes() == 0 {
            return Err(invalid("maxInstructionBytes", "must be positive"));
        }
        match self {
            Self::Stdio(config) => {
                if config.command.is_empty() {
                    return Err(invalid("command", "must not be empty"));
                }
            }
            Self::StreamableHttp(config) => {
                let url = reqwest::Url::parse(&config.url)
                    .map_err(|error| invalid("url", &format!("not a valid URL: {error}")))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(invalid("url", "only http/https endpoints are supported"));
                }
                for (name, value) in &config.headers {
                    reqwest::header::HeaderName::try_from(name.as_str())
                        .map_err(|error| invalid(&format!("headers.{name}"), &error.to_string()))?;
                    reqwest::header::HeaderValue::try_from(value.as_str())
                        .map_err(|error| invalid(&format!("headers.{name}"), &error.to_string()))?;
                }
            }
        }
        Ok(())
    }
}

/// Whether `name` satisfies [`SERVER_NAME_PATTERN`].
fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}
