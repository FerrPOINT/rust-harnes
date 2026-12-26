//! Validated configuration of the MCP server list.
//!
//! Port of `packages/mcp/mcp-client/src/config.ts`: one entry per server,
//! discriminated on `transport` (`stdio` / `streamable-http`). Field names
//! follow the TS camelCase wire shape so a configuration can be authored as
//! JSON/TOML and deserialized directly. [`ServerConfig::validate`] is the one
//! explicit resolve step — misconfiguration fails loud before any connection
//! is attempted. Template values are bound only at connection time.

use std::collections::BTreeMap;
use std::time::Duration;

use dsh_config::is_record_key;
use serde::{Deserialize, Serialize};

use crate::error::McpError;
use crate::protocol::ProtocolVersion;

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

fn default_catalog_description_max_length() -> usize {
    160
}

fn default_tool_call_timeout_ms() -> u64 {
    DEFAULT_TOOL_CALL_TIMEOUT_MS
}

fn default_close_timeout_ms() -> u64 {
    DEFAULT_CLOSE_TIMEOUT_MS
}

fn default_max_instruction_bytes() -> usize {
    DEFAULT_MAX_INSTRUCTION_BYTES
}

fn default_oauth_request_timeout_ms() -> u64 {
    10_000
}

fn default_oauth_authorization_timeout_ms() -> u64 {
    600_000
}

/// Durable authorization identity of a Streamable HTTP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpOAuthConfig {
    /// Stable `mcp-client/<id>` address of the stored grant.
    pub credential_key: String,
    /// Identity of a pre-registered client, when explicitly configured.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Scope requested during explicit authorization.
    #[serde(default)]
    pub scope: Option<String>,
    /// Authorization-server request budget in milliseconds.
    #[serde(default = "default_oauth_request_timeout_ms")]
    pub request_timeout_ms: u64,
    /// Interactive authorization budget in milliseconds.
    #[serde(default = "default_oauth_authorization_timeout_ms")]
    pub authorization_timeout_ms: u64,
}

/// Retry policy for a lost mounted connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ReconnectConfig {
    /// Attempt to reconnect after loss of a mounted connection.
    pub enabled: bool,
    /// Delay before the first attempt.
    pub initial_delay_ms: u64,
    /// Maximum delay and healthy uptime required to reset the attempt budget.
    pub max_delay_ms: u64,
    /// Maximum consecutive attempts.
    pub max_attempts: u32,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            initial_delay_ms: 500,
            max_delay_ms: 30_000,
            max_attempts: 10,
        }
    }
}

/// When tools become visible to an agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolLoading {
    /// Publish all advertised schemas when the server connects.
    #[default]
    Eager,
    /// Publish a loader and let each agent select the tools to admit.
    OnDemand,
}

/// Configuration of one stdio MCP server (`StdioConfig`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StdioConfig {
    /// Stable local namespace of this server's public tool names
    /// (`mcp__<serverName>__<rawName>`); must match [`SERVER_NAME_PATTERN`].
    pub server_name: String,
    /// MCP revision offered to this peer.
    #[serde(default)]
    pub protocol_version: ProtocolVersion,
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
    /// Recovery policy for this server.
    #[serde(default)]
    pub reconnect: ReconnectConfig,
    /// Tool discovery and admission mode.
    #[serde(default)]
    pub tool_loading: ToolLoading,
    /// Size of one catalog summary in UTF-16 code units.
    #[serde(default = "default_catalog_description_max_length")]
    pub catalog_description_max_length: usize,
    /// Resolve explicit credential references in the transport settings.
    #[serde(default)]
    pub expand_templates: bool,
}

/// Configuration of one Streamable HTTP MCP server (`StreamableHttpConfig`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StreamableHttpConfig {
    /// Stable local namespace of this server's public tool names.
    pub server_name: String,
    /// MCP revision offered to this peer.
    #[serde(default)]
    pub protocol_version: ProtocolVersion,
    /// MCP endpoint URL (`http`/`https`).
    pub url: String,
    /// Additional headers attached to MCP requests.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Committed OAuth credential for this endpoint.
    #[serde(default)]
    pub oauth: Option<McpOAuthConfig>,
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
    /// Recovery policy for this server.
    #[serde(default)]
    pub reconnect: ReconnectConfig,
    /// Tool discovery and admission mode.
    #[serde(default)]
    pub tool_loading: ToolLoading,
    /// Size of one catalog summary in UTF-16 code units.
    #[serde(default = "default_catalog_description_max_length")]
    pub catalog_description_max_length: usize,
    /// Resolve explicit credential references in the transport settings.
    #[serde(default)]
    pub expand_templates: bool,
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

    /// MCP revision offered to the server.
    pub fn protocol_version(&self) -> ProtocolVersion {
        match self {
            Self::Stdio(config) => config.protocol_version,
            Self::StreamableHttp(config) => config.protocol_version,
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

    /// Policy used after the mounted connection is lost.
    pub fn reconnect(&self) -> ReconnectConfig {
        match self {
            Self::Stdio(config) => config.reconnect,
            Self::StreamableHttp(config) => config.reconnect,
        }
    }

    pub(crate) fn tool_loading(&self) -> (ToolLoading, usize) {
        match self {
            Self::Stdio(config) => (config.tool_loading, config.catalog_description_max_length),
            Self::StreamableHttp(config) => {
                (config.tool_loading, config.catalog_description_max_length)
            }
        }
    }

    /// Whether this operator-configured server resolves credential references.
    pub fn expand_templates(&self) -> bool {
        match self {
            Self::Stdio(config) => config.expand_templates,
            Self::StreamableHttp(config) => config.expand_templates,
        }
    }

    /// Explicit OAuth configuration, when the HTTP transport uses it.
    pub fn oauth(&self) -> Option<&McpOAuthConfig> {
        match self {
            Self::StreamableHttp(config) => config.oauth.as_ref(),
            Self::Stdio(_) => None,
        }
    }

    /// Whether this server uses references or records from the profile store.
    pub fn uses_credentials(&self) -> bool {
        self.expand_templates() || self.oauth().is_some()
    }

    pub(crate) fn transport_fields(&mut self) -> Vec<(String, &mut String)> {
        match self {
            Self::Stdio(config) => {
                let mut fields = vec![("command".into(), &mut config.command)];
                fields.extend(
                    config
                        .args
                        .iter_mut()
                        .enumerate()
                        .map(|(index, val)| (format!("args[{index}]"), val)),
                );
                fields.extend(
                    config
                        .env
                        .iter_mut()
                        .map(|(key, val)| (format!("env.{key}"), val)),
                );
                fields.extend(config.cwd.iter_mut().map(|val| ("cwd".into(), val)));
                fields
            }
            Self::StreamableHttp(config) => {
                let mut fields = vec![("url".into(), &mut config.url)];
                fields.extend(
                    config
                        .headers
                        .iter_mut()
                        .map(|(key, val)| (format!("headers.{key}"), val)),
                );
                fields
            }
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
        if self.tool_loading().1 < 4 {
            return Err(invalid("catalogDescriptionMaxLength", "must be at least 4"));
        }
        let reconnect = self.reconnect();
        let max_timer_ms = i32::MAX as u64;
        if let Some(oauth) = self.oauth() {
            if !oauth.credential_key.starts_with("mcp-client/")
                || !is_record_key(&oauth.credential_key)
            {
                return Err(invalid(
                    "oauth.credentialKey",
                    "expected a mcp-client/<id> record address",
                ));
            }
            if oauth
                .client_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            {
                return Err(invalid("oauth.clientId", "must not be blank"));
            }
            for (field, timeout) in [
                ("oauth.requestTimeoutMs", oauth.request_timeout_ms),
                (
                    "oauth.authorizationTimeoutMs",
                    oauth.authorization_timeout_ms,
                ),
            ] {
                if !(1..=max_timer_ms).contains(&timeout) {
                    return Err(invalid(field, "must be between 1 and 2147483647"));
                }
            }
        }
        if !(1..=max_timer_ms).contains(&reconnect.max_delay_ms) {
            return Err(invalid(
                "reconnect.maxDelayMs",
                "must be between 1 and 2147483647",
            ));
        }
        if !(1..=reconnect.max_delay_ms).contains(&reconnect.initial_delay_ms) {
            return Err(invalid(
                "reconnect.initialDelayMs",
                "must be positive and at most maxDelayMs",
            ));
        }
        if reconnect.max_attempts == 0 {
            return Err(invalid("reconnect.maxAttempts", "must be positive"));
        }
        if self.expand_templates() {
            for (field, raw) in self.clone().transport_fields() {
                crate::credentials::validate(raw).map_err(|reason| invalid(&field, reason))?;
            }
        }
        self.validate_transport(self.expand_templates())
    }

    pub(crate) fn validate_transport(&self, raw_templates: bool) -> Result<(), McpError> {
        let invalid = |field: &str, reason: &str| McpError::InvalidConfig {
            server: self.server_name().to_owned(),
            field: field.to_owned(),
            reason: reason.to_owned(),
        };
        let resolved =
            |field: &str| !raw_templates || !field.contains(crate::credentials::TEMPLATE_START);
        match self {
            Self::Stdio(config) => {
                if config.command.is_empty() {
                    return Err(invalid("command", "must not be empty"));
                }
            }
            Self::StreamableHttp(config) => {
                if resolved(&config.url) {
                    let url = reqwest::Url::parse(&config.url)
                        .map_err(|error| invalid("url", &format!("not a valid URL: {error}")))?;
                    if !matches!(url.scheme(), "http" | "https") {
                        return Err(invalid("url", "only http/https endpoints are supported"));
                    }
                    if config.oauth.is_some() && !crate::oauth::allowed_url(&url) {
                        return Err(invalid(
                            "url",
                            "OAuth requires HTTPS or loopback HTTP without URL credentials or a fragment",
                        ));
                    }
                }
                for (name, value) in &config.headers {
                    if config.oauth.is_some() && name.eq_ignore_ascii_case("authorization") {
                        return Err(invalid(
                            "headers.authorization",
                            "OAuth owns the Authorization header",
                        ));
                    }
                    let header = reqwest::header::HeaderName::try_from(name.as_str())
                        .map_err(|error| invalid(&format!("headers.{name}"), &error.to_string()))?;
                    if config.protocol_version == ProtocolVersion::Stateless
                        && (matches!(
                            header.as_str(),
                            "mcp-protocol-version"
                                | "mcp-method"
                                | "mcp-name"
                                | "mcp-session-id"
                                | "last-event-id"
                        ) || header.as_str().starts_with("mcp-param-"))
                    {
                        return Err(invalid(
                            &format!("headers.{name}"),
                            "reserved by the MCP transport",
                        ));
                    }
                    if resolved(value) {
                        reqwest::header::HeaderValue::try_from(value.as_str()).map_err(
                            |error| invalid(&format!("headers.{name}"), &error.to_string()),
                        )?;
                    }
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
